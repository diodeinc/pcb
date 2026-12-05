//! Round holes as radius profiles.
//!
//! A round hole through the body is described by its radius as a function
//! of depth: a list of `(z, r)` points from the top down. Equal radii make a
//! cylinder, equal heights a flat shoulder, and both changing a cone. That
//! one description covers plain drills, blind vias, backdrills,
//! counterbores and countersinks, and each becomes exact analytic faces.
//!
//! The body is dielectric plus via fill, so a filled or capped via is not
//! cut, and mask features (tenting, covering, plugging) leave it alone.
//! Machining depths are measured from the outer copper surface, as KiCad
//! measures them, and cut through whatever of the body lies outside it.

use crate::board::{Backdrill, Machining, Mouth, Physical, Via};
use crate::geom::Vec2;

/// A round hole: its centre and `(z, radius)` profile, top down. A radius of zero
/// at either end is the flat floor of a pocket.
#[derive(Clone)]
pub struct RoundHole {
    pub center: Vec2,
    pub profile: Vec<(f64, f64)>,
    /// Radius of the plain drill to fall back to when the machined shape
    /// cannot be placed; `None` when there is no through drill.
    pub(crate) fallback: Option<f64>,
}

impl RoundHole {
    pub fn max_radius(&self) -> f64 {
        self.profile.iter().map(|p| p.1).fold(0.0, f64::max)
    }

    /// Whether the profile is a plain cylinder through the body.
    pub(crate) fn is_plain(&self) -> bool {
        self.profile.len() == 2 && self.profile[0].1 == self.profile[1].1
    }
}

/// Where a drill starts and ends in z, and what is machined around it.
pub(crate) struct DrillSpec {
    pub(crate) r: f64,
    pub(crate) z_top: f64,
    pub(crate) z_bottom: f64,
    pub(crate) machining: Machining,
}

const EPS: f64 = 1e-9;

pub(crate) fn pad_hole(
    center: Vec2,
    r: f64,
    machining: Machining,
    physical: &Physical,
) -> Option<RoundHole> {
    let (z_bottom, z_top) = physical.body();
    profile(
        center,
        DrillSpec {
            r,
            z_top,
            z_bottom,
            machining,
        },
        physical,
        &mut Vec::new(),
    )
}

/// The hole a via cuts, or `None` when it cuts nothing.
pub(crate) fn via_hole(
    center: Vec2,
    via: &Via,
    physical: &Physical,
    warnings: &mut Vec<String>,
) -> Option<RoundHole> {
    let last = physical.copper_z.len().saturating_sub(1) as u32;
    if via.filled {
        // Only a backdrill removes material from a filled via.
        let mut hole: Option<RoundHole> = None;
        for backdrill in via.machining.backdrills.iter().flatten() {
            let Some(pocket) = backdrill_pocket(center, *backdrill, physical, last) else {
                continue;
            };
            if hole.is_some() {
                warnings.push(format!(
                    "via at ({:.3}, {:.3}) mm: only one backdrill is cut on a filled via",
                    center.x, -center.y
                ));
                break;
            }
            hole = Some(pocket);
        }
        return hole;
    }
    let (body_bottom, body_top) = physical.body();
    let (z_top, z_bottom) = if via.top == 0 && via.bottom == last {
        (body_top, body_bottom)
    } else if via.top == 0 {
        (body_top, physical.copper_z[via.bottom as usize].0)
    } else if via.bottom == last {
        (physical.copper_z[via.top as usize].1, body_bottom)
    } else {
        warnings.push(format!(
            "skipped buried via at ({:.3}, {:.3}) mm; the body has no face to cut it from",
            center.x, -center.y
        ));
        return None;
    };
    profile(
        center,
        DrillSpec {
            r: via.drill * 0.5,
            z_top,
            z_bottom,
            machining: via.machining,
        },
        physical,
        warnings,
    )
}

/// The pocket a backdrill leaves on its own, with no drill through it.
fn backdrill_pocket(
    center: Vec2,
    backdrill: Backdrill,
    physical: &Physical,
    last: u32,
) -> Option<RoundHole> {
    let z_end = |layer: u32| physical.copper_z.get(layer as usize).copied();
    let (floor, from_top) = if backdrill.start == 0 {
        (z_end(backdrill.end)?.0, true)
    } else if backdrill.start == last {
        (z_end(backdrill.end)?.1, false)
    } else {
        return None;
    };
    let (bottom, top) = physical.body();
    let floor = floor.clamp(bottom, top);
    let r = backdrill.r;
    let profile = if from_top {
        if floor <= bottom + EPS {
            vec![(top, r), (bottom, r)]
        } else {
            vec![(top, r), (floor, r), (floor, 0.0)]
        }
    } else if floor >= top - EPS {
        vec![(top, r), (bottom, r)]
    } else {
        vec![(floor, 0.0), (floor, r), (bottom, r)]
    };
    Some(RoundHole {
        center,
        profile,
        fallback: None,
    })
}

/// Assemble a drill's profile: what is machined at the top face, the drill
/// itself, and what is machined at the bottom face.
fn profile(
    center: Vec2,
    spec: DrillSpec,
    physical: &Physical,
    warnings: &mut Vec<String>,
) -> Option<RoundHole> {
    let body = physical.body();
    let surface = physical.copper_surface();
    let last = physical.copper_z.len().saturating_sub(1) as u32;
    let reaches_top = spec.z_top >= body.1 - EPS;
    let reaches_bottom = spec.z_bottom <= body.0 + EPS;
    let mut dropped = |what: &str| {
        warnings.push(format!(
            "drill at ({:.3}, {:.3}) mm: {what}",
            center.x, -center.y
        ))
    };

    // Top part, ending at the drill radius.
    let mut top: Vec<(f64, f64)> = Vec::new();
    let front_backdrill = spec
        .machining
        .backdrills
        .iter()
        .flatten()
        .find(|b| b.start == 0)
        .copied();
    if reaches_top {
        if let Some(mouth) = spec.machining.front {
            top = mouth_from_top(mouth, spec.r, body, surface.1, &mut dropped);
        } else if let Some(backdrill) = front_backdrill {
            top = backdrill_from_top(backdrill, spec.r, body, physical, &mut dropped);
        }
        if top.is_empty() {
            top.push((body.1, spec.r));
        }
    } else {
        top.push((spec.z_top, 0.0));
        top.push((spec.z_top, spec.r));
    }

    // Bottom part, starting at the drill radius.
    let mut bottom: Vec<(f64, f64)> = Vec::new();
    let back_backdrill = spec
        .machining
        .backdrills
        .iter()
        .flatten()
        .find(|b| b.start == last && last != 0)
        .copied();
    if reaches_bottom {
        if let Some(mouth) = spec.machining.back {
            bottom = mouth_from_bottom(mouth, spec.r, body, surface.0, &mut dropped);
        } else if let Some(backdrill) = back_backdrill {
            bottom = backdrill_from_bottom(backdrill, spec.r, body, physical, &mut dropped);
        }
        if bottom.is_empty() {
            bottom.push((body.0, spec.r));
        }
    } else {
        bottom.push((spec.z_bottom, spec.r));
        bottom.push((spec.z_bottom, 0.0));
    }

    if top.last().unwrap().0 < bottom[0].0 + EPS {
        dropped("machining from both faces overlaps; using the plain drill");
        top = vec![(spec.z_top, spec.r)];
        bottom = vec![(spec.z_bottom, spec.r)];
        if !reaches_top {
            top.insert(0, (spec.z_top, 0.0));
        }
        if !reaches_bottom {
            bottom.push((spec.z_bottom, 0.0));
        }
    }
    let mut profile = top;
    for point in bottom {
        if profile
            .last()
            .is_none_or(|p| (p.0 - point.0).abs() > EPS || (p.1 - point.1).abs() > EPS)
        {
            profile.push(point);
        }
    }
    Some(RoundHole {
        center,
        profile,
        fallback: (reaches_top && reaches_bottom).then_some(spec.r),
    })
}

/// Points from the top face down to where the drill radius takes over.
/// `body` is the body's `(bottom, top)` and `surface` the front copper
/// surface the depth is measured from.
fn mouth_from_top(
    mouth: Mouth,
    r: f64,
    (bottom, top): (f64, f64),
    surface: f64,
    dropped: &mut impl FnMut(&str),
) -> Vec<(f64, f64)> {
    match mouth {
        Mouth::Counterbore { r: bore, depth } => {
            let floor = surface - depth;
            if bore <= r + EPS {
                dropped("counterbore is no wider than the drill; ignored");
                return Vec::new();
            }
            if floor >= top - EPS {
                return Vec::new();
            }
            if floor <= bottom + EPS {
                return vec![(top, bore), (bottom, bore), (bottom, r)];
            }
            vec![(top, bore), (floor, bore), (floor, r)]
        }
        Mouth::Countersink {
            r: sink,
            depth,
            half_angle,
        } => {
            let slope = half_angle.tan();
            // The cone's radius at height z, `sink` at the copper surface.
            // Through a full body's mask, above that surface, the hole stays
            // `sink` wide, as the mask face's opening is.
            let r_at = |z: f64| (sink - (surface - z) * slope).min(sink);
            let r_top = r_at(top);
            if r_top <= r + EPS {
                return Vec::new();
            }
            let collar = |mut points: Vec<(f64, f64)>| {
                if top > surface + EPS {
                    points.insert(1, (surface, sink));
                }
                points
            };
            let depth = depth.unwrap_or(sink / slope);
            let z_floor = surface - depth;
            let r_floor = (sink - depth * slope).max(0.0);
            if r_floor >= r {
                // The cone ends above the drill radius on a flat shoulder.
                if z_floor <= bottom + EPS {
                    return collar(vec![(top, r_top), (bottom, r_at(bottom)), (bottom, r)]);
                }
                let mut points = vec![(top, r_top), (z_floor, r_floor)];
                if r_floor > r + EPS {
                    points.push((z_floor, r));
                }
                collar(points)
            } else {
                let z_meet = surface - (sink - r) / slope;
                if z_meet <= bottom + EPS {
                    return collar(vec![(top, r_top), (bottom, r_at(bottom).max(r))]);
                }
                collar(vec![(top, r_top), (z_meet, r)])
            }
        }
    }
}

/// Points from where the drill radius ends down to the bottom face, with
/// the depth measured from the back copper `surface`.
fn mouth_from_bottom(
    mouth: Mouth,
    r: f64,
    (bottom, _): (f64, f64),
    surface: f64,
    dropped: &mut impl FnMut(&str),
) -> Vec<(f64, f64)> {
    match mouth {
        Mouth::Counterbore { r: bore, depth } => {
            let ceiling = surface + depth;
            if bore <= r + EPS {
                dropped("counterbore is no wider than the drill; ignored");
                return Vec::new();
            }
            if ceiling <= bottom + EPS {
                return Vec::new();
            }
            vec![(ceiling, r), (ceiling, bore), (bottom, bore)]
        }
        Mouth::Countersink {
            r: sink,
            depth,
            half_angle,
        } => {
            let slope = half_angle.tan();
            // As from the top: `sink` wide through a full body's mask.
            let r_bottom = (sink - (bottom - surface) * slope).min(sink);
            if r_bottom <= r + EPS {
                return Vec::new();
            }
            let collar = |mut points: Vec<(f64, f64)>| {
                if bottom < surface - EPS {
                    points.insert(points.len() - 1, (surface, sink));
                }
                points
            };
            let depth = depth.unwrap_or(sink / slope);
            let z_ceiling = surface + depth;
            let r_ceiling = (sink - depth * slope).max(0.0);
            if r_ceiling >= r {
                let mut points = Vec::new();
                if r_ceiling > r + EPS {
                    points.push((z_ceiling, r));
                }
                points.push((z_ceiling, r_ceiling));
                points.push((bottom, r_bottom));
                collar(points)
            } else {
                let z_meet = surface + (sink - r) / slope;
                collar(vec![(z_meet, r), (bottom, r_bottom)])
            }
        }
    }
}

fn backdrill_from_top(
    backdrill: Backdrill,
    r: f64,
    (bottom, top): (f64, f64),
    physical: &Physical,
    dropped: &mut impl FnMut(&str),
) -> Vec<(f64, f64)> {
    let Some(layer) = physical.copper_z.get(backdrill.end as usize) else {
        return Vec::new();
    };
    if backdrill.r <= r + EPS {
        dropped("backdrill is no wider than the drill; ignored");
        return Vec::new();
    }
    let floor = layer.0.clamp(bottom, top);
    if floor <= bottom + EPS {
        return vec![(top, backdrill.r), (bottom, backdrill.r), (bottom, r)];
    }
    vec![(top, backdrill.r), (floor, backdrill.r), (floor, r)]
}

fn backdrill_from_bottom(
    backdrill: Backdrill,
    r: f64,
    (bottom, top): (f64, f64),
    physical: &Physical,
    dropped: &mut impl FnMut(&str),
) -> Vec<(f64, f64)> {
    let Some(layer) = physical.copper_z.get(backdrill.end as usize) else {
        return Vec::new();
    };
    if backdrill.r <= r + EPS {
        dropped("backdrill is no wider than the drill; ignored");
        return Vec::new();
    }
    let ceiling = layer.1.clamp(bottom, top);
    vec![(ceiling, r), (ceiling, backdrill.r), (bottom, backdrill.r)]
}
