//! Connectivity and assembly data: components files, `eda/data` and
//! netlists, and the positional references that join them.

use std::collections::{HashMap, HashSet};

use super::features::polygon_record;
use super::structure::Layer;
use super::{AttributeTable, Cx};
use crate::contour::Polygon;
use crate::text;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Side {
    Top,
    Bottom,
}

impl Side {
    fn layer(self) -> &'static str {
        match self {
            Side::Top => "comp_+_top",
            Side::Bottom => "comp_+_bot",
        }
    }
}

pub(crate) struct Components {
    path: String,
    list: Vec<Component>,
}

struct Component {
    line: usize,
    name: String,
    package: Option<usize>,
    toeprints: Vec<Toeprint>,
}

struct Toeprint {
    line: usize,
    pin: Option<usize>,
    net: Option<usize>,
    subnet: Option<usize>,
}

const BOM_RECORDS: &[&str] = &[
    "CPN", "PKG", "IPN", "DSC", "VPL_VND", "VPL_MPN", "VND", "MPN", "LNFILE", "QLF", "CHS",
    "PRIORITY",
];

pub(crate) fn read_components(cx: &mut Cx, path: &str, text: &str) -> Components {
    cx.units(path, text);
    let mut attributes = AttributeTable::default();
    let mut list: Vec<Component> = Vec::new();
    let mut names = HashSet::new();
    for line in text::lines(text) {
        let (n, t) = (line.number, line.text);
        if super::is_units(t) {
            continue;
        }
        if let Some(id) = t.strip_prefix("ID=") {
            cx.id(path, n, id.trim());
            continue;
        }
        if attributes.read(cx, path, n, t) {
            continue;
        }
        let record = text::record(t);
        let f = &record.fields;
        match f.first().copied() {
            Some("CMP") => {
                if f.len() < 8 {
                    let message = format!("CMP record needs 8 fields, has {}", f.len());
                    cx.error("record-fields", path, Some(n), message);
                    continue;
                }
                let package = text::index(f[1]);
                if package.is_none() {
                    let message = format!("package reference `{}` is not an index", f[1]);
                    cx.error("record-fields", path, Some(n), message);
                }
                cx.number(path, n, "coordinate", f[2]);
                cx.number(path, n, "coordinate", f[3]);
                cx.angle(path, n, "rotation", f[4]);
                if !matches!(f[5], "N" | "M") {
                    let message = format!("mirror must be N or M, not `{}`", f[5]);
                    cx.error("record-fields", path, Some(n), message);
                }
                if !names.insert(f[6].to_string()) {
                    let message = format!("reference designator `{}` is not unique", f[6]);
                    cx.error("component-duplicate-name", path, Some(n), message);
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                attributes.check(cx, path, n, &record.attributes);
                list.push(Component {
                    line: n,
                    name: f[6].to_string(),
                    package,
                    toeprints: Vec::new(),
                });
            }
            Some("TOP") => {
                let Some(component) = list.last_mut() else {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "TOP record before any CMP record".into(),
                    );
                    continue;
                };
                if f.len() < 9 {
                    let message = format!("TOP record needs 9 fields, has {}", f.len());
                    cx.error("record-fields", path, Some(n), message);
                    continue;
                }
                let pin = text::index(f[1]);
                if pin.is_none() {
                    let message = format!("TOP pin number `{}` is not an index", f[1]);
                    cx.error("record-fields", path, Some(n), message);
                }
                // SNT TOP records refer to a toeprint by its position in the
                // component, not by its pin index, which writers may order
                // freely (Valor writes pin 1 before pin 0).
                component.toeprints.push(Toeprint {
                    line: n,
                    pin,
                    net: text::index(f[6]),
                    subnet: text::index(f[7]),
                });
                cx.number(path, n, "coordinate", f[2]);
                cx.number(path, n, "coordinate", f[3]);
                cx.angle(path, n, "rotation", f[4]);
                if !matches!(f[5], "N" | "M") {
                    let message = format!("mirror must be N or M, not `{}`", f[5]);
                    cx.error("record-fields", path, Some(n), message);
                }
                // Version 7 writers mark unconnected toeprints `-1 -1`.
                let unconnected = !cx.v8 && f[6] == "-1" && f[7] == "-1";
                if !unconnected && (text::index(f[6]).is_none() || text::index(f[7]).is_none()) {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "TOP net and subnet numbers must be indexes".into(),
                    );
                }
            }
            Some("PRP") => {
                if list.is_empty() {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "PRP record before any CMP record".into(),
                    );
                }
                property(cx, path, n, t);
            }
            Some(kind) if BOM_RECORDS.contains(&kind) => {
                if list.is_empty() {
                    let message = format!("{kind} record before any CMP record");
                    cx.error("record-order", path, Some(n), message);
                }
            }
            Some(kind) => {
                let message = format!("`{kind}` is not a components record");
                cx.error("record-unknown", path, Some(n), message);
            }
            None => {}
        }
    }
    Components {
        path: path.to_string(),
        list,
    }
}

fn property(cx: &mut Cx, path: &str, n: usize, t: &str) {
    let ok = text::quoted(t).is_some_and(|(before, _, after)| {
        before.split_whitespace().count() == 2
            && after.split_whitespace().all(|v| text::number(v).is_some())
    });
    if !ok {
        cx.error(
            "record-fields",
            path,
            Some(n),
            "PRP must be `PRP <name> '<value>' [numbers]`".into(),
        );
    }
}

struct Net {
    subnets: Vec<Subnet>,
}

struct Subnet {
    line: usize,
    toeprint: Option<(Side, usize, usize)>,
}

#[derive(PartialEq)]
enum Owner {
    None,
    Net,
    Subnet,
    Group,
    Package,
}

pub(crate) fn check_step(
    cx: &mut Cx,
    base: &str,
    layers: &[Layer],
    counts: &HashMap<String, usize>,
    components: &HashMap<Side, Components>,
    matrix_layer_ids: &HashSet<u32>,
    step_layer_ids: &HashSet<u32>,
) {
    let eda_path = format!("{base}/eda/data");
    let eda = match cx.job.file(&eda_path) {
        Some(file) => {
            let text = cx.text(file);
            Some(read_eda(cx, &file.path, &text, layers, counts))
        }
        None => {
            if components.values().any(|c| !c.list.is_empty()) {
                cx.error(
                    "missing-file",
                    &eda_path,
                    None,
                    "components refer to packages and nets in eda/data, which is missing".into(),
                );
            }
            None
        }
    };
    if let Some((packages, nets)) = &eda {
        cross_check(cx, packages, nets, components, &eda_path);
    }
    for kind in ["cadnet", "refnet"] {
        if let Some(file) = cx.job.file(&format!("{base}/netlists/{kind}/netlist")) {
            let text = cx.text(file);
            check_netlist(cx, &file.path, &text, step_layer_ids);
        }
    }
    if let Some(file) = cx.job.file(&format!("{base}/zones")) {
        let text = cx.text(file);
        check_zones(cx, &file.path, &text, matrix_layer_ids);
    }
    check_boms(cx, base);
}

fn read_eda(
    cx: &mut Cx,
    path: &str,
    text: &str,
    layers: &[Layer],
    counts: &HashMap<String, usize>,
) -> (Vec<usize>, Vec<Net>) {
    let units = cx.units(path, text);
    let mut attributes = AttributeTable::default();
    let mut lyr: Vec<(String, bool, Option<usize>)> = Vec::new();
    let mut nets: Vec<Net> = Vec::new();
    let mut net_names: HashSet<String> = HashSet::new();
    let mut packages: Vec<usize> = Vec::new();
    let mut owner = Owner::None;
    let mut awaiting_outline: Option<usize> = None;
    let mut pin_without_outline: Option<usize> = None;
    let mut contour: Option<(usize, Option<Polygon>, Vec<Polygon>)> = None;

    for line in text::lines(text) {
        let (n, t) = (line.number, line.text);
        if let Some((start, open, polygons)) = contour.as_mut() {
            let f: Vec<&str> = t.split_whitespace().collect();
            match f.first().copied() {
                Some("CE") => {
                    let c = contour.take().expect("inside contour");
                    finish_contour(cx, path, n, c, ("contour", "CE"), units.mm());
                    continue;
                }
                Some("OB" | "OS" | "OC" | "OE") => {
                    if let Some(polygon) = polygon_record(cx, path, n, &f, open, units.mm()) {
                        polygons.push(polygon);
                    }
                    continue;
                }
                _ => {
                    let message = format!("contour from line {start} has no CE before `{t}`");
                    cx.error("record-order", path, Some(n), message);
                    contour = None;
                }
            }
        }
        if super::is_units(t) {
            continue;
        }
        if attributes.read(cx, path, n, t) {
            continue;
        }
        let record = text::record(t);
        let f = &record.fields;
        let Some(&kind) = f.first() else {
            continue;
        };
        let is_outline = matches!(kind, "RC" | "CR" | "SQ" | "CT");
        if let Some(pkg_line) = awaiting_outline.take()
            && !is_outline
        {
            let message =
                format!("package at line {pkg_line} must be followed at once by an outline record");
            cx.error("pkg-outline", path, Some(pkg_line), message);
        }
        if matches!(kind, "PIN" | "PKG" | "NET" | "FGR")
            && let Some(pin_line) = pin_without_outline.take()
        {
            cx.error(
                "pin-outline",
                path,
                Some(pin_line),
                "pin must be followed by at least one outline record".into(),
            );
        }
        match kind {
            "HDR" => {}
            "LYR" => {
                for name in &f[1..] {
                    let lower = name.to_ascii_lowercase();
                    let found = layers.iter().find(|l| l.name == lower);
                    if found.is_none() {
                        let message = format!("LYR names `{name}`, which is not a matrix layer");
                        cx.error("eda-layer", path, Some(n), message);
                    }
                    let is_hole_layer =
                        found.is_some_and(|l| matches!(l.kind.as_str(), "DRILL" | "ROUT"));
                    let count = counts.get(&lower).copied();
                    lyr.push((lower, is_hole_layer, count));
                }
            }
            "PRP" => property(cx, path, n, t),
            "NET" => {
                if f.len() != 2 {
                    let message = if f.len() < 2 {
                        "NET record has no net name".into()
                    } else {
                        "NET name may not contain spaces".into()
                    };
                    cx.error("record-fields", path, Some(n), message);
                } else {
                    let name = f[1];
                    if !is_valid_net_name(name) {
                        let message = format!(
                            "NET name `{name}` must contain only printable ASCII without spaces or `;`"
                        );
                        cx.error("record-fields", path, Some(n), message);
                    } else if name != "$NONE$" && !net_names.insert(name.to_string()) {
                        let message = format!("NET `{name}` is declared more than once");
                        cx.warn("eda-duplicate-net", path, Some(n), message);
                    }
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                attributes.check(cx, path, n, &record.attributes);
                nets.push(Net {
                    subnets: Vec::new(),
                });
                owner = Owner::Net;
            }
            "SNT" => {
                let Some(net) = nets
                    .last_mut()
                    .filter(|_| matches!(owner, Owner::Net | Owner::Subnet))
                else {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "SNT record outside a NET".into(),
                    );
                    continue;
                };
                let toeprint = match f.get(1).copied() {
                    Some("TOP") => {
                        let side = match f.get(2).copied() {
                            Some("T") => Some(Side::Top),
                            Some("B") => Some(Side::Bottom),
                            _ => None,
                        };
                        let comp = f.get(3).and_then(|v| text::index(v));
                        let toep = f.get(4).and_then(|v| text::index(v));
                        match (side, comp, toep) {
                            (Some(side), Some(comp), Some(toep)) => Some((side, comp, toep)),
                            _ => {
                                cx.error(
                                    "record-fields",
                                    path,
                                    Some(n),
                                    "SNT TOP needs a side (T or B), a component and a toeprint index".into(),
                                );
                                None
                            }
                        }
                    }
                    Some(kind @ ("VIA" | "TRC")) => {
                        if f.len() != 2 {
                            let message = format!(
                                "SNT {kind} takes no extra parameters, has {}",
                                f.len() - 2
                            );
                            cx.error("record-fields", path, Some(n), message);
                        }
                        None
                    }
                    Some("PLN") => {
                        let ok = f.len() == 5
                            && matches!(f.get(2).copied(), Some("S" | "O"))
                            && matches!(f.get(3).copied(), Some("C" | "R" | "O" | "E"))
                            && f.get(4)
                                .and_then(|v| text::number(v))
                                .is_some_and(|v| v >= 0.0);
                        if !ok {
                            cx.error(
                                "record-fields",
                                path,
                                Some(n),
                                "SNT PLN needs fill type S|O, cutout type C|R|O|E and a non-negative fill size"
                                    .into(),
                            );
                        }
                        None
                    }
                    other => {
                        let message = format!(
                            "subnet type must be TOP, VIA, TRC or PLN, not `{}`",
                            other.unwrap_or("")
                        );
                        cx.error("record-fields", path, Some(n), message);
                        None
                    }
                };
                net.subnets.push(Subnet { line: n, toeprint });
                owner = Owner::Subnet;
            }
            "FID" => {
                if !matches!(owner, Owner::Subnet | Owner::Group) {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "FID record outside a subnet or feature group".into(),
                    );
                }
                if f.len() != 4 || !matches!(f[1], "C" | "L" | "H") {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "FID must be `FID <C|L|H> <layer index> <feature index>`".into(),
                    );
                    continue;
                }
                let layer = text::index(f[2]).and_then(|i| lyr.get(i));
                match (layer, text::index(f[3])) {
                    (None, _) => {
                        let message = format!("layer index {} is not in the LYR record", f[2]);
                        cx.error("fid-ref", path, Some(n), message);
                    }
                    (Some((layer, is_hole_layer, _)), _) if f[1] == "H" && !*is_hole_layer => {
                        let message = format!(
                            "FID H references layer `{layer}`, which is not a DRILL or ROUT layer"
                        );
                        cx.error("fid-ref", path, Some(n), message);
                    }
                    (Some((layer, is_hole_layer, _)), _) if f[1] == "C" && *is_hole_layer => {
                        let message = format!(
                            "FID C references drill/rout layer `{layer}`; use FID H for holes"
                        );
                        cx.error("fid-ref", path, Some(n), message);
                    }
                    (Some((layer, _, Some(count))), Some(feature)) if feature >= *count => {
                        let message = format!(
                            "feature {feature} is past the {count} features of layer {layer}"
                        );
                        cx.error("fid-ref", path, Some(n), message);
                    }
                    (Some(_), Some(_)) => {}
                    (Some(_), None) => {
                        let message = format!("feature index `{}` is not an index", f[3]);
                        cx.error("fid-ref", path, Some(n), message);
                    }
                }
            }
            "FGR" => {
                if f.get(1).copied() != Some("TEXT") {
                    let message = format!(
                        "FGR type must be TEXT, not `{}`",
                        f.get(1).copied().unwrap_or("")
                    );
                    cx.error("record-fields", path, Some(n), message);
                }
                owner = Owner::Group;
            }
            "PKG" => {
                if f.len() < 7 {
                    let message = format!("PKG record needs 7 fields, has {}", f.len());
                    cx.error("record-fields", path, Some(n), message);
                } else {
                    let v: Vec<Option<f64>> = f[2..7]
                        .iter()
                        .map(|t| cx.number(path, n, "package dimension", t))
                        .collect();
                    if let [_, Some(x0), Some(y0), Some(x1), Some(y1)] = v[..]
                        && (x0 > x1 || y0 > y1)
                    {
                        cx.warn(
                            "pkg-bbox",
                            path,
                            Some(n),
                            "package bounding box minimum exceeds its maximum".into(),
                        );
                    }
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                attributes.check(cx, path, n, &record.attributes);
                packages.push(0);
                owner = Owner::Package;
                awaiting_outline = Some(n);
            }
            "PIN" => {
                if owner != Owner::Package {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "PIN record outside a PKG".into(),
                    );
                } else if let Some(pins) = packages.last_mut() {
                    *pins += 1;
                }
                let ok = f.len() >= 8
                    && matches!(f[2], "T" | "B" | "S")
                    && matches!(f[6], "E" | "M" | "N" | "U")
                    && matches!(f[7], "S" | "D" | "T" | "R" | "P" | "N" | "H" | "U");
                if !ok {
                    cx.error(
                        "pin-fields",
                        path,
                        Some(n),
                        "PIN must be `PIN <name> <T|B|S> <x> <y> <fhs> <E|M|N|U> <S|D|T|R|P|N|H|U>`"
                            .into(),
                    );
                } else {
                    cx.number(path, n, "coordinate", f[3]);
                    cx.number(path, n, "coordinate", f[4]);
                    cx.number(path, n, "finished hole size", f[5]);
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                pin_without_outline = Some(n);
            }
            "RC" | "CR" | "SQ" => {
                if owner != Owner::Package {
                    let message = format!("{kind} outline record outside a PKG or PIN");
                    cx.error("record-order", path, Some(n), message);
                }
                let want = if kind == "RC" { 5 } else { 4 };
                if f.len() < want {
                    let message = format!("{kind} record needs {want} fields, has {}", f.len());
                    cx.error("record-fields", path, Some(n), message);
                } else {
                    for token in &f[1..want] {
                        cx.number(path, n, "outline dimension", token);
                    }
                }
                pin_without_outline = None;
            }
            "CT" => {
                if owner != Owner::Package {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "CT outline record outside a PKG or PIN".into(),
                    );
                }
                contour = Some((n, None, Vec::new()));
                pin_without_outline = None;
            }
            _ => {
                let message = format!("`{kind}` is not an eda/data record");
                cx.error("record-unknown", path, Some(n), message);
            }
        }
    }
    if let Some(pkg_line) = awaiting_outline {
        let message =
            format!("package at line {pkg_line} must be followed at once by an outline record");
        cx.error("pkg-outline", path, Some(pkg_line), message);
    }
    if let Some(pin_line) = pin_without_outline {
        cx.error(
            "pin-outline",
            path,
            Some(pin_line),
            "pin must be followed by at least one outline record".into(),
        );
    }
    if let Some((start, _, _)) = contour {
        cx.error(
            "record-order",
            path,
            Some(start),
            "contour has no CE record".into(),
        );
    }
    (packages, nets)
}

fn cross_check(
    cx: &mut Cx,
    packages: &[usize],
    nets: &[Net],
    components: &HashMap<Side, Components>,
    eda_path: &str,
) {
    // Reference designators must be unique across both sides of the board.
    if let (Some(top), Some(bot)) = (components.get(&Side::Top), components.get(&Side::Bottom)) {
        let top_names: HashSet<&str> = top.list.iter().map(|c| c.name.as_str()).collect();
        for comp in &bot.list {
            if top_names.contains(comp.name.as_str()) {
                let message = format!(
                    "reference designator `{}` is also used on {}",
                    comp.name,
                    Side::Top.layer()
                );
                cx.error(
                    "component-duplicate-name",
                    &bot.path,
                    Some(comp.line),
                    message,
                );
            }
        }
    }
    for (&side, file) in components {
        for (comp_index, component) in file.list.iter().enumerate() {
            let pkg_pins = match component.package {
                Some(package) if package >= packages.len() => {
                    let message = format!(
                        "package {package} is past the {} PKG records in eda/data",
                        packages.len()
                    );
                    cx.error(
                        "component-package-ref",
                        &file.path,
                        Some(component.line),
                        message,
                    );
                    None
                }
                Some(package) => Some(packages[package]),
                None => None,
            };
            for (toep_index, toeprint) in component.toeprints.iter().enumerate() {
                if let (Some(pin), Some(pin_count)) = (toeprint.pin, pkg_pins)
                    && pin >= pin_count
                {
                    let message = format!(
                        "pin {pin} is past the {pin_count} PIN records of package {}",
                        component.package.unwrap_or(0)
                    );
                    cx.error("toeprint-pin-ref", &file.path, Some(toeprint.line), message);
                }
                let (Some(net), Some(subnet)) = (toeprint.net, toeprint.subnet) else {
                    continue;
                };
                let found = nets.get(net).and_then(|n| n.subnets.get(subnet));
                let problem = match found {
                    None if net >= nets.len() => Some(format!(
                        "net {net} is past the {} NET records in eda/data",
                        nets.len()
                    )),
                    None => Some(format!("net {net} has no subnet {subnet}")),
                    Some(s) => match s.toeprint {
                        Some(target) if target == (side, comp_index, toep_index) => None,
                        Some((s2, c2, t2)) => Some(format!(
                            "net {net} subnet {subnet} (eda/data line {}) is toeprint {t2} of component {c2} on {}",
                            s.line,
                            s2.layer()
                        )),
                        None => Some(format!(
                            "net {net} subnet {subnet} (eda/data line {}) is not a toeprint subnet",
                            s.line
                        )),
                    },
                };
                if let Some(problem) = problem {
                    cx.error("toeprint-net-ref", &file.path, Some(toeprint.line), problem);
                }
            }
        }
    }
    for (net_index, net) in nets.iter().enumerate() {
        for (subnet_index, subnet) in net.subnets.iter().enumerate() {
            let Some((side, comp, toep)) = subnet.toeprint else {
                continue;
            };
            let toeprints = components
                .get(&side)
                .and_then(|c| c.list.get(comp))
                .map(|c| &c.toeprints);
            let problem = match toeprints {
                None => Some(format!("{} has no component {comp}", side.layer())),
                Some(list) if toep >= list.len() => Some(format!(
                    "component {comp} on {} has {} toeprints, not {}",
                    side.layer(),
                    list.len(),
                    toep + 1
                )),
                // A toeprint whose own reference is a valid round trip to
                // another subnet means two subnets claim it.
                Some(list) => match (list[toep].net, list[toep].subnet) {
                    (Some(n), Some(s))
                        if (n, s) != (net_index, subnet_index)
                            && nets.get(n).and_then(|n| n.subnets.get(s)).is_some_and(
                                |other| other.toeprint == Some((side, comp, toep)),
                            ) =>
                    {
                        Some(format!(
                            "toeprint {toep} of component {comp} on {} belongs to net {n} subnet {s}",
                            side.layer()
                        ))
                    }
                    _ => None,
                },
            };
            if let Some(problem) = problem {
                cx.error("subnet-toeprint-ref", eda_path, Some(subnet.line), problem);
            }
        }
    }
}

fn is_valid_net_name(name: &str) -> bool {
    !name.is_empty() && name.chars().all(|c| c.is_ascii_graphic() && c != ';')
}

fn check_netlist(cx: &mut Cx, path: &str, text: &str, step_layer_ids: &HashSet<u32>) {
    cx.units(path, text);
    let mut header_seen = false;
    let mut points_seen = false;
    let mut nets = 0usize;
    let mut serials = HashSet::new();
    let mut net_names = HashSet::new();
    let mut first_bad_point: Option<(usize, String)> = None;
    let mut bad_points = 0usize;
    for line in text::lines(text) {
        let (n, t) = (line.number, line.text);
        if super::is_units(t) {
            continue;
        }
        let f: Vec<&str> = t.split_whitespace().collect();
        if !header_seen {
            header_seen = true;
            // Valor itself writes the flags upper case.
            let flag = |v: &str| matches!(v, "y" | "n" | "Y" | "N");
            let ok = f.len() >= 3
                && f[0] == "H"
                && f[1].eq_ignore_ascii_case("optimize")
                && flag(f[2])
                && (f.len() == 3
                    || (f.len() == 5 && f[3].eq_ignore_ascii_case("staggered") && flag(f[4])));
            if !ok {
                cx.error(
                    "netlist-header",
                    path,
                    Some(n),
                    "the first netlist line must be `H optimize <y|n> [staggered <y|n>]`".into(),
                );
            }
            if f.first() == Some(&"H") {
                continue;
            }
        }
        if let Some(serial) = f[0].strip_prefix('$') {
            if points_seen {
                cx.error(
                    "netlist-order",
                    path,
                    Some(n),
                    "net declarations `$<serial> <name>` must precede net points".into(),
                );
            }
            match text::index(serial) {
                Some(idx) => {
                    if !serials.insert(idx) {
                        let message = format!("net serial `{serial}` is declared more than once");
                        cx.error("netlist-net-serial", path, Some(n), message);
                    } else if idx != nets {
                        let message = format!(
                            "net serial `{serial}` should be {nets}; nets are numbered from 0"
                        );
                        cx.warn("netlist-net-serial", path, Some(n), message);
                    }
                }
                None => {
                    let message = format!("net serial `{serial}` is not a non-negative integer");
                    cx.error("netlist-net-serial", path, Some(n), message);
                }
            }
            if f.len() != 2 {
                cx.error(
                    "netlist-net-name",
                    path,
                    Some(n),
                    "net names may not contain spaces".into(),
                );
            } else {
                let name = f[1];
                if !is_valid_net_name(name) {
                    let message = format!(
                        "net name `{name}` must contain only printable ASCII without spaces or `;`"
                    );
                    cx.error("netlist-net-name", path, Some(n), message);
                } else if name != "$NONE$" && !net_names.insert(name.to_string()) {
                    let message = format!("net name `{name}` is declared more than once");
                    cx.warn("netlist-duplicate-net", path, Some(n), message);
                }
            }
            nets += 1;
            continue;
        }
        points_seen = true;
        if let Some(problem) = netlist_point(&f, &serials, step_layer_ids) {
            bad_points += 1;
            first_bad_point.get_or_insert((n, problem));
        }
    }
    if !header_seen {
        cx.error(
            "netlist-header",
            path,
            None,
            "the first netlist line must be `H optimize <y|n> [staggered <y|n>]`".into(),
        );
    }
    if let Some((line, problem)) = first_bad_point {
        let more = if bad_points > 1 {
            format!(" ({} more points)", bad_points - 1)
        } else {
            String::new()
        };
        cx.error(
            "netlist-point",
            path,
            Some(line),
            format!("{problem}{more}"),
        );
    }
}

/// Why a net point line is malformed.
/// Points name nets by the serials declared in `$<serial>` records.
fn netlist_point(
    f: &[&str],
    serials: &HashSet<usize>,
    step_layer_ids: &HashSet<u32>,
) -> Option<String> {
    if f.len() < 7 {
        return Some(format!(
            "net point needs at least 7 fields, has {}",
            f.len()
        ));
    }
    match f[0].strip_prefix('-') {
        Some("1") => {}
        Some(_) => return Some(format!("net number `{}` is not -1 or an index", f[0])),
        None => match text::index(f[0]) {
            Some(net) if serials.contains(&net) => {}
            _ => {
                return Some(format!(
                    "net number `{}` is not a declared net serial",
                    f[0]
                ));
            }
        },
    }
    let Some(radius) = text::number(f[1]) else {
        return Some("radius, x and y must be numbers".into());
    };
    if text::number(f[2]).is_none() || text::number(f[3]).is_none() {
        return Some("radius, x and y must be numbers".into());
    }
    if radius < 0.0 {
        return Some(format!("radius `{}` must be non-negative", f[1]));
    }
    let side = f[4];
    let legacy_inner = side
        .strip_prefix('I')
        .is_some_and(|rest| text::index(rest).is_some());
    if !matches!(side, "T" | "D" | "B" | "I") && !legacy_inner {
        return Some(format!("side must be T, D, B or I, not `{side}`"));
    }
    // Width and height follow only when both are numbers.
    let at = if let Some(w) = text::number(f[5]) {
        // Update 4 p.134 specifies zero for sized pads. KiCad also writes
        // dimensions with the unit-independent cadnet SMD marker (p.133).
        if radius != 0.0 && radius != 0.002 {
            return Some("drilled points cannot have pad width and height".into());
        }
        let Some(h) = text::number(f[6]) else {
            return Some("height must follow width as a number".into());
        };
        if w < 0.0 || h < 0.0 {
            return Some("width and height must be non-negative".into());
        }
        7
    } else {
        5
    };
    if !matches!(
        (f.get(at), f.get(at + 1)),
        (Some(&("e" | "m")), Some(&("e" | "c" | "p" | "s")))
    ) {
        return Some("end point must be e|m and exposure e|c|p|s".into());
    }
    let mut ld_seen = false;
    let mut i = at + 2;
    while i < f.len() {
        let tok = f[i];
        if tok == "staggered" {
            if i + 3 >= f.len()
                || text::number(f[i + 1]).is_none()
                || text::number(f[i + 2]).is_none()
                || text::number(f[i + 3]).is_none_or(|sr| sr < 0.0)
            {
                return Some(
                    "`staggered` must be followed by three numbers <sx> <sy> <sr> (sr >= 0)".into(),
                );
            }
            i += 4;
            continue;
        }
        if matches!(tok, "c" | "v" | "f" | "t" | "m" | "x" | "e") {
            i += 1;
            continue;
        }
        if let Some(by) = tok.strip_prefix("by=") {
            if !matches!(by, "c" | "s" | "b" | "a" | "n") {
                return Some(format!("`by={by}` must be c, s, b, a or n"));
            }
            i += 1;
            continue;
        }
        if let Some(val) = tok
            .strip_prefix("arsize_top=")
            .or_else(|| tok.strip_prefix("arsize_bot="))
        {
            if text::number(val).is_none_or(|v| v < 0.0) {
                return Some(format!("`{tok}` must be a non-negative number"));
            }
            i += 1;
            continue;
        }
        if let Some(val) = tok.strip_prefix("is_shrink=") {
            if !matches!(val, "y" | "n" | "yes" | "no") {
                return Some(format!("`is_shrink={val}` must be y, n, yes or no"));
            }
            i += 1;
            continue;
        }
        if let Some(ld) = tok.strip_prefix("ld=") {
            ld_seen = true;
            match text::index(ld).and_then(|v| u32::try_from(v).ok()) {
                // Side B falls back to the TOP and BOTTOM layers.
                Some(uid) if side == "B" || step_layer_ids.contains(&uid) => {}
                _ => return Some(format!("`ld={ld}` is not a matrix or layer ID")),
            }
            i += 1;
            continue;
        }
        return Some(format!("unknown net point attribute `{tok}`"));
    }
    if side == "I" && !ld_seen {
        return Some("inner-layer net point (side I) must specify `ld=<layer_id>`".into());
    }
    None
}

fn finish_contour(
    cx: &mut Cx,
    path: &str,
    end_line: usize,
    (start, open, polygons): (usize, Option<Polygon>, Vec<Polygon>),
    (kind, end_tag): (&str, &str),
    mm: f64,
) {
    if open.is_some() {
        cx.error(
            "polygon-not-closed",
            path,
            Some(end_line),
            format!("{end_tag} ends the {kind} inside a polygon"),
        );
    }
    super::features::polygon_set(cx, path, start, &polygons, mm, kind);
}

/// Validate `steps/<step>/zones`: `ZONE`, `LYR`, `PRP` and surface records.
fn check_zones(cx: &mut Cx, path: &str, text: &str, matrix_layer_ids: &HashSet<u32>) {
    let units = cx.units(path, text);
    let mut zone_names = HashSet::new();
    let mut zone_layers: Option<HashSet<u32>> = None;
    let mut surface: Option<(usize, Option<Polygon>, Vec<Polygon>)> = None;
    // The current zone's line and its number of surfaces; a zone is one surface.
    let mut zone_line = None;
    let mut zone_surfaces = 0;
    let one_surface = |cx: &mut Cx, zone: Option<usize>, count: usize| {
        if let Some(line) = zone
            && count != 1
        {
            let message = format!("a zone is one surface, this has {count}");
            cx.error("zone-surface", path, Some(line), message);
        }
    };

    for line in text::lines(text) {
        let (n, t) = (line.number, line.text);
        if let Some((start, open, polygons)) = surface.as_mut() {
            let f: Vec<&str> = t.split_whitespace().collect();
            match f.first().copied() {
                Some("SE") => {
                    let s = surface.take().expect("inside surface");
                    finish_contour(cx, path, n, s, ("surface", "SE"), units.mm());
                    zone_surfaces += 1;
                    continue;
                }
                Some("OB" | "OS" | "OC" | "OE") => {
                    if let Some(polygon) = polygon_record(cx, path, n, &f, open, units.mm()) {
                        polygons.push(polygon);
                    }
                    continue;
                }
                _ => {
                    let message = format!("surface from line {start} has no SE before `{t}`");
                    cx.error("surface-unclosed", path, Some(n), message);
                    surface = None;
                }
            }
        }
        if super::is_units(t) {
            continue;
        }
        if let Some(id) = t.strip_prefix("ID=") {
            cx.id(path, n, id.trim());
            continue;
        }
        let record = text::record(t);
        let f = &record.fields;
        match f.first().copied() {
            Some("ZONE") => {
                let Some(&name) = f.get(1) else {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "ZONE record has no name".into(),
                    );
                    continue;
                };
                cx.name(path, Some(n), "zone", name);
                if !zone_names.insert(name.to_ascii_lowercase()) {
                    let message = format!("zone `{name}` is listed twice");
                    cx.error("zone-duplicate", path, Some(n), message);
                }
                if let Some(uid) = t
                    .split_once(';')
                    .and_then(|(_, rest)| rest.trim().strip_prefix("UID="))
                {
                    cx.id(path, n, uid.trim());
                } else if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                zone_layers = Some(HashSet::new());
                one_surface(cx, zone_line.replace(n), std::mem::take(&mut zone_surfaces));
            }
            Some("LYR") => {
                let Some(layers) = zone_layers.as_mut() else {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "LYR record before any ZONE".into(),
                    );
                    continue;
                };
                for tok in &f[1..] {
                    match text::index(tok).and_then(|v| u32::try_from(v).ok()) {
                        Some(uid) if matrix_layer_ids.contains(&uid) => {
                            layers.insert(uid);
                        }
                        Some(uid) => {
                            let message = format!("zone LYR ID `{uid}` is not a matrix layer ID");
                            cx.error("zone-layer", path, Some(n), message);
                        }
                        None => {
                            let message = format!("zone LYR `{tok}` is not a layer ID");
                            cx.error("zone-layer", path, Some(n), message);
                        }
                    }
                }
            }
            Some("PRP") => {
                let Some(layers) = &zone_layers else {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "PRP record before any ZONE".into(),
                    );
                    continue;
                };
                if f.len() < 5 || !matches!(f[1], "enlarge_zone" | "copper_area") {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "zone PRP must be `PRP <enlarge_zone|copper_area> <value> <units> <layer_ids...>`"
                            .into(),
                    );
                    continue;
                }
                cx.number(path, n, f[1], f[2]);
                for tok in &f[4..] {
                    match text::index(tok).and_then(|v| u32::try_from(v).ok()) {
                        Some(uid) if layers.contains(&uid) => {}
                        _ => {
                            let message =
                                format!("zone PRP layer `{tok}` is not in the zone's LYR record");
                            cx.error("zone-layer", path, Some(n), message);
                        }
                    }
                }
            }
            Some("S") => {
                if zone_layers.is_none() {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "surface before any ZONE".into(),
                    );
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                surface = Some((n, None, Vec::new()));
            }
            Some(kind) => {
                let message = format!("`{kind}` is not a zones record");
                cx.error("record-unknown", path, Some(n), message);
            }
            None => {}
        }
    }
    if let Some((start, _, _)) = surface {
        cx.error(
            "surface-unclosed",
            path,
            Some(start),
            "surface has no SE record".into(),
        );
    }
    one_surface(cx, zone_line, zone_surfaces);
}

/// Validate `steps/<step>/boms/<bom>/bom` section structure, QLF values and
/// LNFILE references.
fn check_boms(cx: &mut Cx, base: &str) {
    for name in cx.job.subdirs(&format!("{base}/boms")) {
        let bom_dir = format!("{base}/boms/{name}");
        let Some(file) = cx.job.file(&format!("{bom_dir}/bom")) else {
            continue;
        };
        let path = &file.path;
        let text = cx.text(file);
        let mut section: Option<(&str, usize)> = None;
        let mut ended = false;
        for line in text::lines(&text) {
            let (n, t) = (line.number, line.text);
            let f: Vec<&str> = t.split_whitespace().collect();
            let Some(&kind) = f.first() else {
                continue;
            };
            if ended {
                let message = format!("`{kind}` follows FILE_END, which must be the last record");
                cx.error("bom-section", path, Some(n), message);
                break;
            }
            match kind {
                "HEADER" | "DESC_ALIASES" | "RD_CPN" | "CPN_MPN" | "CP" => {
                    if let Some((open, open_line)) = section {
                        cx.error(
                            "bom-section",
                            path,
                            Some(n),
                            format!("{kind} started before {open} (line {open_line}) ended"),
                        );
                    }
                    section = Some((kind, n));
                }
                "HEADER_END" | "DESC_ALIASES_END" | "RD_CPN_END" | "CPN_MPN_END" | "CPN_MN_END"
                | "CP_END" => {
                    let expected = match section.map(|(s, _)| s) {
                        Some("HEADER") => kind == "HEADER_END",
                        Some("DESC_ALIASES") => kind == "DESC_ALIASES_END",
                        Some("RD_CPN") => kind == "RD_CPN_END",
                        Some("CPN_MPN") => matches!(kind, "CPN_MPN_END" | "CPN_MN_END"),
                        Some("CP") => kind == "CP_END",
                        _ => false,
                    };
                    if !expected {
                        cx.error("bom-section", path, Some(n), format!("unexpected `{kind}`"));
                    }
                    section = None;
                }
                "FILE_END" => ended = true,
                "QLF" => {
                    if !matches!(f.get(1).copied(), Some("-1" | "0" | "1")) {
                        let message = format!(
                            "QLF must be -1, 0 or 1, not `{}`",
                            f.get(1).copied().unwrap_or("")
                        );
                        cx.error("record-fields", path, Some(n), message);
                    }
                }
                "LNFILE" => {
                    if f.len() < 3 || text::index(f[1]).is_none() {
                        cx.error(
                            "record-fields",
                            path,
                            Some(n),
                            "LNFILE must be `LNFILE <line> <filename>`".into(),
                        );
                    } else {
                        let target = format!("{bom_dir}/files/{}", f[2]);
                        if cx.job.file(&target).is_none() {
                            cx.warn(
                                "bom-lnfile",
                                path,
                                Some(n),
                                format!("LNFILE `{}` is missing from {bom_dir}/files/", f[2]),
                            );
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some((open, open_line)) = section {
            cx.error(
                "bom-section",
                path,
                Some(open_line),
                format!("BOM section `{open}` has no end record"),
            );
        }
        if !ended {
            cx.warn(
                "bom-section",
                path,
                None,
                "BOM file does not end with FILE_END".into(),
            );
        }
    }
}
