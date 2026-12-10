//! Lower one pcb-ir artwork layer into an ODB++ features file, the ODB++
//! counterpart of `gerberx2::from_artwork`.
//!
//! Standard apertures flash as standard symbols, round strokes draw as lines
//! and arcs, and everything else becomes surfaces regularized on a 1 µm grid,
//! so each surface is a simple polygon whatever its source fill rule.

use anyhow::{Result, anyhow};
use pcb_ir::dialects::artwork::legalize::bake_aperture_basis;
use pcb_ir::dialects::artwork::{ApertureShape, Document, Geometry, PaintStage};
use pcb_ir::geom::path::{ContourBuf, PathOp, stroke_to_fill};
use pcb_ir::geom::region::{self, Ring};
use pcb_ir::geom::{
    Affine2, FillRule, GeometryAccuracy, LineCap, Point, Polarity, Segment, StrokePatternMark,
    StrokeStyle,
};

use crate::write::{Attr, Features, Polygon, um};

/// What an artwork object carries into the records it lowers to: their
/// attributes, and the net they join.
#[derive(Debug, Clone, Default)]
pub struct Tag<N> {
    pub attrs: Vec<Attr>,
    pub net: Option<N>,
}

/// A layer's features, and the records of each object on a net, as the
/// object's net and its records' indices.
pub struct Lowered<N> {
    pub features: Features,
    pub nets: Vec<(N, std::ops::Range<usize>)>,
}

/// The grid surfaces are regularized on, as for Gerber regions: CAM systems
/// resolve a few nanometres at best, so a contour simple only at 1 nm can
/// read back self-intersecting.
const SURFACE_GRID_MM: f64 = 0.001;
const SURFACE_MAX_VERTICES: usize = 5000;

/// The features of `doc`'s first layer, final cutouts painted last, each
/// object's records tagged by `tag` of its metadata.
pub fn lower_artwork_layer<L: Clone, O: Clone, N>(
    doc: &Document<L, O>,
    accuracy: GeometryAccuracy,
    tag: impl Fn(&O) -> Tag<N>,
) -> Result<Lowered<N>> {
    let doc = pcb_ir::dialects::artwork::expand_instances(doc);
    let mut features = Features::default();
    let mut nets = Vec::new();
    let Some(layer) = doc.layers.first() else {
        return Ok(Lowered { features, nets });
    };
    let objects = layer.objects.slice(&doc.objects);
    let (cutouts, painted): (Vec<_>, Vec<_>) = objects
        .iter()
        .partition(|object| object.order.stage == PaintStage::FinalCutout);
    for object in painted.into_iter().chain(cutouts) {
        let polarity = object.polarity;
        let Tag { attrs, net } = tag(&object.meta);
        let attrs = &attrs[..];
        let first = features.len();
        match object.geometry {
            Geometry::Region { path } => {
                let path = &doc.arena.paths[path as usize];
                let fill_rule = path.fill_rule().unwrap_or(FillRule::NonZero);
                surfaces(
                    &mut features,
                    &doc.arena.path_contours(path),
                    fill_rule,
                    polarity,
                    attrs,
                    accuracy,
                )?;
            }
            Geometry::Stroke { path } => {
                let path = &doc.arena.paths[path as usize];
                let stroke = path.stroke().ok_or_else(|| {
                    anyhow!("artwork stroke references a path without stroke paint")
                })?;
                for contour in doc.arena.path_contours(path) {
                    stroke_features(&mut features, contour, stroke, polarity, attrs, accuracy)?;
                }
            }
            Geometry::Flash {
                aperture,
                transform,
            } => {
                let aperture = doc.apertures.get(aperture as usize).ok_or_else(|| {
                    anyhow!("artwork flash references missing aperture {aperture}")
                })?;
                let basis = Affine2 {
                    m02: 0.0,
                    m12: 0.0,
                    ..transform
                };
                let baked = bake_aperture_basis(aperture, basis);
                let at = Point::new(transform.m02, transform.m12);
                match standard_symbol(&baked.shape, baked.hole_diameter) {
                    Some(symbol) => {
                        features.pad(at, &symbol, polarity, attrs);
                    }
                    None => {
                        let contours = baked
                            .contours()
                            .into_iter()
                            .map(|contour| contour.transformed(Affine2::translation(at)))
                            .collect::<Vec<_>>();
                        surfaces(
                            &mut features,
                            &contours,
                            baked.fill_rule(),
                            polarity,
                            attrs,
                            accuracy,
                        )?;
                    }
                }
            }
            Geometry::Instance { .. } | Geometry::GridInstance { .. } => {
                unreachable!("instance expansion leaves only primitive geometry")
            }
        }
        if let Some(net) = net
            && features.len() > first
        {
            nets.push((net, first..features.len()));
        }
    }
    Ok(Lowered { features, nets })
}

/// The standard symbol of an axis-aligned aperture, sized in microns, or
/// `None` when only a surface images it.
fn standard_symbol(shape: &ApertureShape, hole: f64) -> Option<String> {
    let positive = |values: &[f64]| values.iter().all(|v| v.is_finite() && *v > 0.0);
    match *shape {
        ApertureShape::Circle { diameter } if positive(&[diameter]) => Some(if hole > 0.0 {
            if hole >= diameter {
                return None;
            }
            format!("donut_r{}x{}", um(diameter), um(hole))
        } else {
            format!("r{}", um(diameter))
        }),
        _ if hole > 0.0 => None,
        ApertureShape::Rectangle { width, height } if positive(&[width, height]) => {
            Some(format!("rect{}x{}", um(width), um(height)))
        }
        ApertureShape::Obround { width, height } if positive(&[width, height]) => {
            Some(format!("oval{}x{}", um(width), um(height)))
        }
        ApertureShape::RoundRect {
            width,
            height,
            radius,
        } if positive(&[width, height]) => {
            let radius = radius.min(width.min(height) / 2.0);
            Some(if radius > 0.0 {
                format!("rect{}x{}xr{}", um(width), um(height), um(radius))
            } else {
                format!("rect{}x{}", um(width), um(height))
            })
        }
        _ => None,
    }
}

/// A stroked contour: round strokes as draws, any other cap that shows as
/// the surfaces it covers.
fn stroke_features(
    features: &mut Features,
    contour: ContourBuf,
    stroke: StrokeStyle,
    polarity: Polarity,
    attrs: &[Attr],
    accuracy: GeometryAccuracy,
) -> Result<()> {
    if stroke.width <= 0.0 {
        return Ok(());
    }
    let open_ends = {
        let count = |op| contour.cmds.iter().filter(|cmd| cmd.op == op).count();
        !stroke.is_solid() || count(PathOp::MoveTo) > count(PathOp::Close)
    };
    if stroke.cap != LineCap::Round && open_ends {
        let filled = stroke_to_fill(&[contour], stroke, accuracy)?.unwrap_or_default();
        return surfaces(
            features,
            &filled,
            FillRule::NonZero,
            polarity,
            attrs,
            accuracy,
        );
    }
    let symbol = format!("r{}", um(stroke.width));
    let segments = contour
        .flattened_curves(accuracy)?
        .segments()
        .collect::<Vec<_>>();
    for mark in pcb_ir::geom::stroke_pattern_marks(&segments, stroke.pattern, stroke.width) {
        match mark {
            StrokePatternMark::Dash(segments) => {
                for segment in segments {
                    match segment {
                        Segment::Line { start, end } => {
                            features.line(start, end, &symbol, polarity, attrs)
                        }
                        Segment::Arc(arc) => features.arc(
                            arc.start,
                            arc.end,
                            arc.center,
                            arc.clockwise,
                            &symbol,
                            polarity,
                            attrs,
                        ),
                        Segment::Ellipse(_) => {
                            unreachable!("flattened curves are lines and circular arcs")
                        }
                    };
                }
            }
            StrokePatternMark::Dot(at) => {
                features.pad(at, &symbol, polarity, attrs);
            }
        }
    }
    Ok(())
}

/// A filled set as surfaces, one simple island each.
fn surfaces(
    features: &mut Features,
    contours: &[ContourBuf],
    fill_rule: FillRule,
    polarity: Polarity,
    attrs: &[Attr],
    accuracy: GeometryAccuracy,
) -> Result<()> {
    if contours.is_empty() {
        return Ok(());
    }
    // Snapping to the grid costs its rounding, so curves flatten within what
    // remains.
    let rounding = region::grid_rounding_error(SURFACE_GRID_MM);
    let curves = GeometryAccuracy::new(accuracy.max_error_mm() - rounding)?;
    let (rings, uncertainty_mm) = region::flatten_within(contours, curves)?;
    accuracy.check(uncertainty_mm + rounding)?;
    for ring in region::decompose_on_grid(rings, fill_rule, SURFACE_GRID_MM, SURFACE_MAX_VERTICES)?
    {
        features.surface(&[(ring_polygon(&ring), false)], polarity, attrs);
    }
    Ok(())
}

/// Closed contours as polygons, curves flattened within `accuracy`.
pub fn polygons(contours: &[ContourBuf], accuracy: GeometryAccuracy) -> Result<Vec<Polygon>> {
    let (rings, _) = region::flatten_within(contours, accuracy)?;
    Ok(rings.iter().map(ring_polygon).collect())
}

fn ring_polygon(ring: &Ring) -> Polygon {
    ring.iter().map(|&[x, y]| Point::new(x, y)).collect()
}
