//! Step CAD netlist (`steps/<step>/netlists/cadnet/netlist`): electrical test
//! nets and endpoints for bare-board flying-probe and fixture testing.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;

use pcb_ir::geom::Point;

use super::mm;

/// A step's `netlists/cadnet/netlist` file.
#[derive(Debug, Clone, Default)]
pub struct Netlist {
    pub nets: Vec<NetlistNet>,
}

/// One net in a netlist (`$<serial> <name>`) and its test points.
#[derive(Debug, Clone)]
pub struct NetlistNet {
    pub name: String,
    pub points: Vec<NetPoint>,
}

/// One net point record in a netlist.
#[derive(Debug, Clone, PartialEq)]
pub struct NetPoint {
    pub at: Point,
    /// Drill radius in mm for drilled or slotted holes, or `None` for
    /// non-drilled pads.
    pub drill_radius: Option<f64>,
    /// Pad `(width, height)` in mm for non-drilled pads (written with
    /// `radius = 0` when present).
    pub size: Option<(f64, f64)>,
    pub side: Side,
    pub epoint: EndPoint,
    pub exposure: Exposure,
    pub via: bool,
    pub fiducial: bool,
    pub testpoint: bool,
    /// Stagger `(sx, sy, sr)`; drilled holes carry `(0, 0, 0)` when not
    /// staggered.
    pub staggered: Option<(f64, f64, f64)>,
}

/// Which side a net point is accessible from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Side {
    Top,
    Bottom,
    Both,
    /// Inner layer, by matrix row index (emits `I` with `ld=<layer_id>`).
    Inner(usize),
}

/// Whether a net point is an end point (`e`) or a mid point (`m`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndPoint {
    End,
    Mid,
}

/// Solder mask exposure of a net point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exposure {
    /// Exposed on both sides (`e`).
    Exposed,
    /// Covered on both sides (`c`).
    Covered,
    /// Covered on top/primary side, exposed on bottom (`p`).
    CoveredTop,
    /// Covered on bottom/secondary side, exposed on top (`s`).
    CoveredBottom,
}

impl Netlist {
    /// Matrix rows referenced by inner-layer net points (`Side::Inner`).
    pub(super) fn inner_rows(&self, out: &mut BTreeSet<usize>) {
        for net in &self.nets {
            for point in &net.points {
                if let Side::Inner(row) = point.side {
                    out.insert(row);
                }
            }
        }
    }

    /// The `cadnet/netlist` file text.
    pub(super) fn text(&self, layer_ids: &HashMap<usize, u32>) -> String {
        let mut out = "UNITS=MM\nH optimize n staggered n\n".to_string();
        for (serial, net) in self.nets.iter().enumerate() {
            let _ = writeln!(out, "${serial} {}", net.name);
        }
        let has_points = self.nets.iter().any(|n| !n.points.is_empty());
        if has_points {
            out.push_str("#\n#Netlist points\n#\n");
        }
        for (serial, net) in self.nets.iter().enumerate() {
            for point in &net.points {
                let side = match point.side {
                    Side::Top => 'T',
                    Side::Bottom => 'D',
                    Side::Both => 'B',
                    Side::Inner(_) => 'I',
                };
                let epoint = match point.epoint {
                    EndPoint::End => 'e',
                    EndPoint::Mid => 'm',
                };
                let exp = match point.exposure {
                    Exposure::Exposed => 'e',
                    Exposure::Covered => 'c',
                    Exposure::CoveredTop => 'p',
                    Exposure::CoveredBottom => 's',
                };
                let _ = write!(out, "{serial} ");
                match (point.drill_radius, point.size) {
                    (Some(radius), _) => {
                        let _ = write!(
                            out,
                            "{} {} {} {side} {epoint} {exp}",
                            mm(radius),
                            mm(point.at.x),
                            mm(point.at.y)
                        );
                    }
                    (None, Some((w, h))) => {
                        let _ = write!(
                            out,
                            "0 {} {} {side} {} {} {epoint} {exp}",
                            mm(point.at.x),
                            mm(point.at.y),
                            mm(w),
                            mm(h)
                        );
                    }
                    (None, None) => {
                        let _ = write!(
                            out,
                            "0.002 {} {} {side} {epoint} {exp}",
                            mm(point.at.x),
                            mm(point.at.y)
                        );
                    }
                }
                if let Some((sx, sy, sr)) = point.staggered {
                    let _ = write!(out, " staggered {} {} {}", mm(sx), mm(sy), mm(sr));
                }
                if point.via {
                    out.push_str(" v");
                }
                if point.fiducial {
                    out.push_str(" f");
                }
                if point.testpoint {
                    out.push_str(" t");
                }
                if let Side::Inner(row) = point.side
                    && let Some(&uid) = layer_ids.get(&row)
                {
                    let _ = write!(out, " ld={uid}");
                }
                out.push('\n');
            }
        }
        out
    }
}
