//! Step CAD netlist (`steps/<step>/netlists/cadnet/netlist`): electrical test
//! nets and endpoints for bare-board flying-probe and fixture testing.

use std::collections::HashMap;
use std::fmt::Write as _;

use pcb_ir::geom::Point;

use super::Mm;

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
    /// The `cadnet/netlist` file text.
    pub(super) fn text(&self, layer_ids: &HashMap<usize, u32>) -> String {
        let mut out = "UNITS=MM\nH optimize n staggered n\n".to_string();
        for (serial, net) in self.nets.iter().enumerate() {
            let _ = writeln!(out, "${serial} {}", net.name);
        }
        if self.nets.iter().any(|n| !n.points.is_empty()) {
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
                let r =
                    point
                        .drill_radius
                        .unwrap_or(if point.size.is_some() { 0.0 } else { 0.002 });
                let _ = write!(
                    out,
                    "{serial} {} {} {} {side}",
                    Mm(r),
                    Mm(point.at.x),
                    Mm(point.at.y)
                );
                if point.drill_radius.is_none()
                    && let Some((w, h)) = point.size
                {
                    let _ = write!(out, " {} {}", Mm(w), Mm(h));
                }
                let _ = write!(out, " {epoint} {exp}");
                if let Some((sx, sy, sr)) = point.staggered {
                    let _ = write!(out, " staggered {} {} {}", Mm(sx), Mm(sy), Mm(sr));
                }
                for (flag, tag) in [
                    (point.via, " v"),
                    (point.fiducial, " f"),
                    (point.testpoint, " t"),
                ] {
                    if flag {
                        out.push_str(tag);
                    }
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
