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
    package: Option<usize>,
    toeprints: Vec<Toeprint>,
}

struct Toeprint {
    line: usize,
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
                if f.len() < 7 {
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
                // SNT TOP records refer to a toeprint by its position in the
                // component, not by its pin index, which writers may order
                // freely (Valor writes pin 1 before pin 0).
                component.toeprints.push(Toeprint {
                    line: n,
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
            Some("PRP") => property(cx, path, n, t),
            Some(kind) if BOM_RECORDS.contains(&kind) => {}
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
    Group,
    Package,
}

pub(crate) fn check_step(
    cx: &mut Cx,
    base: &str,
    layers: &[Layer],
    counts: &HashMap<String, usize>,
    components: &HashMap<Side, Components>,
) {
    let eda_path = format!("{base}/eda/data");
    let eda = match cx.job.file(&eda_path) {
        Some(file) => {
            let path = file.path.clone();
            let text = cx.text(file).into_owned();
            Some(read_eda(cx, &path, &text, layers, counts))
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
        cross_check(cx, *packages, nets, components, &eda_path);
    }
    for kind in ["cadnet", "refnet"] {
        if let Some(file) = cx.job.file(&format!("{base}/netlists/{kind}/netlist")) {
            let path = file.path.clone();
            let text = cx.text(file).into_owned();
            check_netlist(cx, &path, &text);
        }
    }
}

fn read_eda(
    cx: &mut Cx,
    path: &str,
    text: &str,
    layers: &[Layer],
    counts: &HashMap<String, usize>,
) -> (usize, Vec<Net>) {
    let units = cx.units(path, text);
    let mut attributes = AttributeTable::default();
    let mut lyr: Vec<String> = Vec::new();
    let mut nets: Vec<Net> = Vec::new();
    let mut packages = 0usize;
    let mut owner = Owner::None;
    let mut awaiting_outline: Option<usize> = None;
    let mut pin_without_outline: Option<usize> = None;
    let mut contour: Option<(usize, Option<Polygon>)> = None;

    for line in text::lines(text) {
        let (n, t) = (line.number, line.text);
        if let Some((start, open)) = contour.as_mut() {
            let f: Vec<&str> = t.split_whitespace().collect();
            match f.first().copied() {
                Some("CE") => {
                    if open.is_some() {
                        cx.error(
                            "polygon-not-closed",
                            path,
                            Some(n),
                            "CE ends the contour inside a polygon".into(),
                        );
                    }
                    contour = None;
                    continue;
                }
                Some("OB" | "OS" | "OC" | "OE") => {
                    polygon_record(cx, path, n, &f, open, units.mm());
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
            cx.warn(
                "pin-outline",
                path,
                Some(pin_line),
                "pin has no outline record".into(),
            );
        }
        match kind {
            "HDR" => {}
            "LYR" => {
                for name in &f[1..] {
                    let lower = name.to_ascii_lowercase();
                    if !layers.iter().any(|l| l.name == lower) {
                        let message = format!("LYR names `{name}`, which is not a matrix layer");
                        cx.error("eda-layer", path, Some(n), message);
                    }
                    lyr.push(lower);
                }
            }
            "PRP" => property(cx, path, n, t),
            "NET" => {
                if f.len() < 2 {
                    cx.error(
                        "record-fields",
                        path,
                        Some(n),
                        "NET record has no net name".into(),
                    );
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
                let Some(net) = nets.last_mut().filter(|_| owner == Owner::Net) else {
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
                    Some("VIA" | "TRC") => None,
                    Some("PLN") => {
                        let ok = matches!(f.get(2).copied(), Some("S" | "O"))
                            && matches!(f.get(3).copied(), Some("C" | "R" | "O" | "E"))
                            && f.get(4).is_some_and(|v| text::number(v).is_some());
                        if !ok {
                            cx.error(
                                "record-fields",
                                path,
                                Some(n),
                                "SNT PLN needs fill type S|O, cutout type C|R|O|E and a fill size"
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
            }
            "FID" => {
                if !matches!(owner, Owner::Net | Owner::Group) {
                    cx.error(
                        "record-order",
                        path,
                        Some(n),
                        "FID record outside a subnet or feature group".into(),
                    );
                }
                if f.len() < 4 || !matches!(f[1], "C" | "L" | "H") {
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
                    (Some(layer), Some(feature)) => {
                        if let Some(&count) = counts.get(layer)
                            && feature >= count
                        {
                            let message = format!(
                                "feature {feature} is past the {count} features of layer {layer}"
                            );
                            cx.error("fid-ref", path, Some(n), message);
                        }
                    }
                    (Some(_), None) => {
                        let message = format!("feature index `{}` is not an index", f[3]);
                        cx.error("fid-ref", path, Some(n), message);
                    }
                }
            }
            "FGR" => owner = Owner::Group,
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
                packages += 1;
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
                }
                if let Some(id) = record.id {
                    cx.id(path, n, id);
                }
                pin_without_outline = Some(n);
            }
            "RC" | "CR" | "SQ" => {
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
                contour = Some((n, None));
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
        cx.warn(
            "pin-outline",
            path,
            Some(pin_line),
            "pin has no outline record".into(),
        );
    }
    if let Some((start, _)) = contour {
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
    packages: usize,
    nets: &[Net],
    components: &HashMap<Side, Components>,
    eda_path: &str,
) {
    for (&side, file) in components {
        for (comp_index, component) in file.list.iter().enumerate() {
            if let Some(package) = component.package
                && package >= packages
            {
                let message =
                    format!("package {package} is past the {packages} PKG records in eda/data");
                cx.error(
                    "component-package-ref",
                    &file.path,
                    Some(component.line),
                    message,
                );
            }
            for (toep_index, toeprint) in component.toeprints.iter().enumerate() {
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

fn check_netlist(cx: &mut Cx, path: &str, text: &str) {
    cx.units(path, text);
    let mut header_seen = false;
    let mut nets = 0usize;
    let mut serials = HashSet::new();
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
            if text::index(serial) != Some(nets) {
                let message =
                    format!("net serial `{serial}` should be {nets}; nets are numbered from 0");
                cx.warn("netlist-net-serial", path, Some(n), message);
            }
            if f.len() != 2 {
                cx.error(
                    "netlist-net-name",
                    path,
                    Some(n),
                    "net names may not contain spaces".into(),
                );
            }
            if let Some(serial) = text::index(serial) {
                serials.insert(serial);
            }
            nets += 1;
            continue;
        }
        if let Some(problem) = netlist_point(&f, &serials) {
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
fn netlist_point(f: &[&str], serials: &HashSet<usize>) -> Option<String> {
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
    if f[1..4].iter().any(|v| text::number(v).is_none()) {
        return Some("radius, x and y must be numbers".into());
    }
    let side = f[4];
    let legacy_inner = side
        .strip_prefix('I')
        .is_some_and(|rest| text::index(rest).is_some());
    if !matches!(side, "T" | "D" | "B" | "I") && !legacy_inner {
        return Some(format!("side must be T, D, B or I, not `{side}`"));
    }
    // Width and height follow only when both are numbers.
    let at = if text::number(f[5]).is_some() {
        if text::number(f[6]).is_none() {
            return Some("height must follow width as a number".into());
        }
        7
    } else {
        5
    };
    match (f.get(at), f.get(at + 1)) {
        (Some(&("e" | "m")), Some(&("e" | "c" | "p" | "s"))) => None,
        _ => Some("end point must be e|m and exposure e|c|p|s".into()),
    }
}
