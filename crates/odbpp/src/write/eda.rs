//! Step EDA data (`steps/<step>/eda/data`): net connectivity, subnets, and
//! feature references (`FID`).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use super::mm;

/// A step's `eda/data` file: the nets and the features that compose them.
#[derive(Debug, Clone, Default)]
pub struct Eda {
    pub nets: Vec<Net>,
}

/// One electrical net (`NET` record) and its subnets.
#[derive(Debug, Clone)]
pub struct Net {
    pub name: String,
    pub subnets: Vec<Subnet>,
}

/// One subnet (`SNT` record) and the features (`FID` records) it owns.
#[derive(Debug, Clone)]
pub struct Subnet {
    pub kind: SubnetKind,
    pub fids: Vec<Fid>,
}

/// The kind of an `SNT` record.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SubnetKind {
    Trace,
    Via,
    Plane {
        fill: PlaneFill,
        cutout: PlaneCutout,
        fill_size: f64,
    },
}

/// Fill style of an `SNT PLN` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneFill {
    Solid,
    Outline,
}

/// Cutout style of an `SNT PLN` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaneCutout {
    Circle,
    Rect,
    Octagon,
    Exact,
}

/// One `FID` reference to a feature record on a matrix row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fid {
    pub kind: FidKind,
    /// Matrix row index, matching `Step::features`.
    pub row: usize,
    /// 0-based feature record index in that row's `features` file.
    pub feature: usize,
}

/// Feature kind of an `FID` record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FidKind {
    Copper,
    Laminate,
    Hole,
}

impl Eda {
    /// The `eda/data` file text, resolving matrix rows to `layer_names`.
    pub(super) fn text(&self, layer_names: &[String], source: &str) -> String {
        let mut rows = BTreeMap::<usize, usize>::new();
        for net in &self.nets {
            for subnet in &net.subnets {
                for fid in &subnet.fids {
                    rows.entry(fid.row).or_insert(0);
                }
            }
        }
        let mut out = format!("HDR {source}\nUNITS=MM\n");
        if !rows.is_empty() {
            out.push_str("LYR");
            for (index, (&row, slot)) in rows.iter_mut().enumerate() {
                *slot = index;
                let _ = write!(out, " {}", layer_names[row]);
            }
            out.push('\n');
        }
        for (net_index, net) in self.nets.iter().enumerate() {
            let _ = write!(out, "#NET {net_index}\nNET {}\n", net.name);
            for subnet in &net.subnets {
                match subnet.kind {
                    SubnetKind::Trace => out.push_str("SNT TRC\n"),
                    SubnetKind::Via => out.push_str("SNT VIA\n"),
                    SubnetKind::Plane {
                        fill,
                        cutout,
                        fill_size,
                    } => {
                        let fill = match fill {
                            PlaneFill::Solid => 'S',
                            PlaneFill::Outline => 'O',
                        };
                        let cutout = match cutout {
                            PlaneCutout::Circle => 'C',
                            PlaneCutout::Rect => 'R',
                            PlaneCutout::Octagon => 'O',
                            PlaneCutout::Exact => 'E',
                        };
                        let _ = writeln!(out, "SNT PLN {fill} {cutout} {}", mm(fill_size));
                    }
                }
                for fid in &subnet.fids {
                    let kind = match fid.kind {
                        FidKind::Copper => 'C',
                        FidKind::Laminate => 'L',
                        FidKind::Hole => 'H',
                    };
                    let lyr = rows[&fid.row];
                    let _ = writeln!(out, "FID {kind} {lyr} {}", fid.feature);
                }
            }
        }
        out
    }
}
