//! Read an assembly panel's fixed features from its IPC-2581 file.
//!
//! The interposer stacks under the assembly panel on the same tooling
//! pins, so its outline, tooling holes, and global fiducials are
//! *inherited* from the generated panel (`pcbc ipc2581 board-array
//! create` output) rather than recomputed — they cannot drift. Mouse-bite
//! perforations share the panel's drill layer but are not tooling, so
//! they are left out. On top of
//! the panel's holes we add the folded A7 tile's corner tooling, the
//! fixture connector plate's registration; exactly coincident holes
//! collapse, so holes either overlap perfectly or not at all.
//!
//! IPC-2581 is Y-up while KiCad boards are Y-down; everything returned
//! here is already flipped into the KiCad sheet frame.

use anyhow::{Context, Result, bail};
use ipc2581::types::{LayerFunction, Side};
use pcb_ir::dialects::ipc::{
    ArtworkScope, Design, FeatureKind, FiducialKind, LayerId, PlatingKind, SimpleShape, is_copper,
    root_step,
};
use pcb_ir::geom::{Point, Segment};

use crate::pattern::mate_dims;

/// Corner tooling matches the board-array generator's spec.
const CORNER_TOOLING_DIA_MM: f64 = 2.1;
const CORNER_TOOLING_INSET_MM: f64 = 3.0;
const EPS: f64 = 1e-6;

/// The panel's fixed features, in the KiCad sheet frame.
#[derive(Debug)]
pub struct Panel {
    pub width: f64,
    pub height: f64,
    /// Board outline as drawable primitives.
    pub outline: Vec<Outline>,
    /// NPTH tooling holes: (center, drill diameter).
    pub holes: Vec<([f64; 2], f64)>,
    /// The ones among `holes` that are the fixture connector plate's
    /// ([`Panel::with_tile`]): the panel itself has no hole there.
    pub tile_holes: Vec<[f64; 2]>,
    /// Global fiducial centers per face.
    pub fids_top: Vec<[f64; 2]>,
    pub fids_bottom: Vec<[f64; 2]>,
    /// Mouse-bite perforation centers: where the boards' break-away tabs
    /// bridge the channels around them.
    pub mouse_bites: Vec<[f64; 2]>,
    /// The region `[x0, y0, x1, y1]` the interposer is cut to, where every
    /// pogo must sit and the DUT plate covers, when the bed constrains it
    /// ([`crate::bed::Bed::fit`]).
    pub envelope: Option<[f64; 4]>,
    /// The part of the envelope the DUT plate covers, when a strip of it
    /// is left open for parts ([`crate::sheet::fit`]).
    pub shrouded: Option<[f64; 4]>,
    /// The panel lies face down: its top face is the probed one, and
    /// everything here is as the bed sees it, turned over left to right.
    pub face_down: bool,
}

impl Panel {
    /// The holes drilled in the panel itself, which a locating pin can
    /// pass through.
    pub fn tooling(&self) -> Vec<([f64; 2], f64)> {
        self.holes
            .iter()
            .filter(|(at, _)| !self.tile_holes.contains(at))
            .copied()
            .collect()
    }

    /// The panel turned face down, left to right: what a bed sees of a
    /// panel probed on its top face. For the panel's own features only,
    /// before [`Panel::with_tile`] adds the fixture plate's.
    fn mirrored(mut self) -> Self {
        let width = self.width;
        let flip = |[x, y]: [f64; 2]| [width - x, y];
        for outline in &mut self.outline {
            *outline = match *outline {
                Outline::Line { start, end } => Outline::Line {
                    start: flip(start),
                    end: flip(end),
                },
                Outline::Arc { start, mid, end } => Outline::Arc {
                    start: flip(start),
                    mid: flip(mid),
                    end: flip(end),
                },
            };
        }
        for (at, _) in &mut self.holes {
            *at = flip(*at);
        }
        for at in self
            .fids_top
            .iter_mut()
            .chain(&mut self.fids_bottom)
            .chain(&mut self.mouse_bites)
        {
            *at = flip(*at);
        }
        std::mem::swap(&mut self.fids_top, &mut self.fids_bottom);
        self.face_down = !self.face_down;
        self
    }

    /// Add the folded A7 tile's corner tooling (fixture connector plate
    /// registration) at the sheet's origin corner, where the S13 lands
    /// are ([`crate::pattern::oriented_s13`]); exactly coincident holes
    /// collapse. The tile is the fixture's, not the panel's: it stays put
    /// however the panel lies.
    fn with_tile(mut self) -> Self {
        let (mate_w, mate_h) = mate_dims(self.width, self.height);
        let inset = CORNER_TOOLING_INSET_MM;
        let mut tile_holes: Vec<[f64; 2]> = Vec::new();
        for xy in [
            [inset, inset],
            [mate_w - inset, inset],
            [mate_w - inset, mate_h - inset],
            [inset, mate_h - inset],
        ] {
            if !self
                .holes
                .iter()
                .any(|(hole, _)| (hole[0] - xy[0]).abs() < EPS && (hole[1] - xy[1]).abs() < EPS)
            {
                self.holes.push((xy, CORNER_TOOLING_DIA_MM));
                tile_holes.push(xy);
            }
        }
        // Rail fiducials can land next to a tile corner hole (their positions
        // depend on the packed board's dimensions). The tile is the fixture
        // contract and cannot move, so the colliding fiducial copy is dropped
        // instead — the others carry the registration.
        let clear_of_tile = |fid: &[f64; 2]| {
            tile_holes.iter().all(|hole| {
                let d = ((hole[0] - fid[0]).powi(2) + (hole[1] - fid[1]).powi(2)).sqrt();
                d >= CORNER_TOOLING_DIA_MM / 2.0 + 1.5
            })
        };
        self.fids_top.retain(clear_of_tile);
        self.fids_bottom.retain(clear_of_tile);
        self.tile_holes = tile_holes;
        self
    }
}

/// One outline primitive. Arcs carry a KiCad-style mid point.
#[derive(Debug, Clone, Copy)]
pub enum Outline {
    Line {
        start: [f64; 2],
        end: [f64; 2],
    },
    Arc {
        start: [f64; 2],
        mid: [f64; 2],
        end: [f64; 2],
    },
}

/// Extract the panel features from an imported IPC-2581 file, for a panel
/// lying face up.
pub fn extract(design: &Design) -> Result<Panel> {
    extract_facing(design, false)
}

/// [`extract`], for a panel that lies `face_down` when its top face is
/// the probed one. Its own features turn over with it, left to right; the
/// fixture plate's registration holes do not.
pub fn extract_facing(design: &Design, face_down: bool) -> Result<Panel> {
    let panel = features(design)?;
    Ok(if face_down { panel.mirrored() } else { panel }.with_tile())
}

/// The panel's own features, face up.
fn features(design: &Design) -> Result<Panel> {
    let doc = &design.geometry;
    let (_, step) = root_step(doc).context("panel has no step")?;
    let profile = step
        .profiles
        .slice(&doc.profiles)
        .first()
        .and_then(|profile| {
            doc.arena
                .path_contours(doc.arena.path(profile.outer_path))
                .into_iter()
                .next()
        })
        .context("panel step has no board profile")?;

    // Sheet dimensions from the profile's bounds; the generator anchors the
    // array at the origin.
    let bounds = profile.bbox;
    if bounds.min.x.abs() > 0.1 || bounds.min.y.abs() > 0.1 {
        bail!(
            "panel profile does not start at the origin (found {}, {})",
            bounds.min.x,
            bounds.min.y
        );
    }
    let (width, height) = (bounds.max.x, bounds.max.y);
    // Only standard A-series panels: the fixture plate and its
    // registration are a fixed contract per sheet size.
    let standard = [
        (74.0, 105.0),
        (105.0, 148.0),
        (148.0, 210.0),
        (210.0, 297.0),
    ];
    if !standard.iter().any(|(a, b)| {
        ((width - a).abs() < 0.1 && (height - b).abs() < 0.1)
            || ((width - b).abs() < 0.1 && (height - a).abs() < 0.1)
    }) {
        bail!(
            "unsupported panel size {width} × {height} mm; interposers exist for the \
             standard A7/A6/A5/A4 board-array sheets"
        );
    }
    // Y-up IPC frame → Y-down KiCad frame.
    let flip = |p: Point| [p.x, height - p.y];

    let mut outline = Vec::new();
    for segment in profile.segments() {
        outline.push(match segment {
            Segment::Line { start, end } => Outline::Line {
                start: flip(start),
                end: flip(end),
            },
            // Mid point of the sweep in the source frame; a pure Y flip then
            // carries all three points into the KiCad frame (the three-point
            // arc needs no direction flag).
            Segment::Arc(arc) => {
                let half = arc.sweep_radians() / 2.0;
                let start = arc.start.angle_from(arc.center);
                let mid = arc.point_at(if arc.clockwise {
                    start - half
                } else {
                    start + half
                });
                Outline::Arc {
                    start: flip(arc.start),
                    mid: flip(mid),
                    end: flip(arc.end),
                }
            }
            Segment::Ellipse(_) => bail!("panel profile has an elliptical edge"),
        });
    }

    // Tooling holes and global fiducials are the array's own features: those
    // of every Step that frames the boards, wherever the array turns it.
    let mut holes: Vec<([f64; 2], f64)> = Vec::new();
    let mut fids_top = Vec::new();
    let mut fids_bottom = Vec::new();
    let mut mouse_bites = Vec::new();
    for (index, layer) in design.layer_definitions.iter().enumerate() {
        let drill = layer.layer_function == LayerFunction::Drill;
        let fiducials = match layer.side {
            Some(Side::Top) if is_copper(layer.layer_function) => Some(&mut fids_top),
            Some(Side::Bottom) if is_copper(layer.layer_function) => Some(&mut fids_bottom),
            _ => None,
        };
        if !drill && fiducials.is_none() {
            continue;
        }
        let layer = design.materialize_layer(LayerId(index as u32), ArtworkScope::ArraySupport)?;
        let features = layer.features.iter();
        if let Some(fiducials) = fiducials {
            fiducials.extend(
                features
                    .filter(|feature| feature.fiducial_kind == FiducialKind::Global)
                    .map(|feature| flip(feature.center)),
            );
        } else {
            for feature in features {
                let Some(diameter) = feature.shape.and_then(SimpleShape::hole_size) else {
                    continue;
                };
                if feature.kind != FeatureKind::Hole
                    || feature.intent.plating != PlatingKind::NonPlated
                {
                    continue;
                }
                // Mouse-bite perforations break the panel apart; they share
                // the tooling holes' layer and plating, but the interposer
                // has no tabs, and drilling them would cut lands and pogo
                // pads.
                if feature.is_mouse_bite() {
                    mouse_bites.push(flip(feature.center));
                } else {
                    holes.push((flip(feature.center), diameter));
                }
            }
        }
    }
    if holes.is_empty() {
        bail!("panel has no non-plated tooling holes; is this a board-array file?");
    }

    Ok(Panel {
        width,
        height,
        outline,
        holes,
        tile_holes: Vec::new(),
        fids_top,
        fids_bottom,
        mouse_bites,
        envelope: None,
        shrouded: None,
        face_down: false,
    })
}
