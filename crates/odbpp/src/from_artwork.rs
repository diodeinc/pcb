//! Lower one pcb-ir artwork layer into an ODB++ features file, the ODB++
//! counterpart of `gerberx2::from_artwork`.
//!
//! Standard apertures flash as standard symbols, round strokes draw as lines
//! and arcs, and everything else becomes surfaces regularized on a 1 µm grid:
//! one surface per island, with its holes.

use anyhow::{Result, anyhow};
use pcb_ir::dialects::artwork::legalize::bake_aperture_basis;
use pcb_ir::dialects::artwork::{ApertureShape, Document, Geometry, PaintStage};
use pcb_ir::geom::path::{ContourBuf, PathOp, stroke_to_fill};
use pcb_ir::geom::region;
use pcb_ir::geom::{
    Affine2, FillRule, GeometryAccuracy, LineCap, Point, Polarity, StrokePatternMark, StrokeStyle,
};

use crate::write::{Attr, Features, um};

/// What an artwork object carries into the records it lowers to: their
/// attributes, and the net they join.
#[derive(Debug, Clone, Default)]
pub struct Tag<N> {
    pub attrs: Vec<Attr>,
    pub net: Option<N>,
}

/// A layer's features, and the records of each object on a net, as the
/// object's net and its records' indices.
#[derive(Debug, Clone, Default)]
pub struct Lowered<N> {
    pub features: Features,
    pub nets: Vec<(N, std::ops::Range<usize>)>,
}

/// The grid surfaces are regularized on, as for Gerber regions: CAM systems
/// resolve a few nanometres at best, so a contour simple only at 1 nm can
/// read back self-intersecting.
const SURFACE_GRID_MM: f64 = 0.001;

/// The features of `doc`'s first layer, final cutouts painted last, each
/// object's records tagged by `tag` of its metadata.
pub fn lower_artwork_layer<L: Clone, O: Clone, N>(
    doc: &Document<L, O>,
    accuracy: GeometryAccuracy,
    tag: impl Fn(&O) -> Tag<N>,
) -> Result<Lowered<N>> {
    let expanded;
    let doc = if doc.blocks.is_empty() {
        doc
    } else {
        expanded = pcb_ir::dialects::artwork::expand_instances(doc);
        &expanded
    };
    let (mut features, mut nets) = (Features::default(), Vec::new());
    let Some(layer) = doc.layers.first() else {
        return Ok(Lowered { features, nets });
    };
    let objects = layer.objects.slice(&doc.objects);
    for is_cutout in [false, true] {
        for obj in objects
            .iter()
            .filter(|o| (o.order.stage == PaintStage::FinalCutout) == is_cutout)
        {
            let pol = obj.polarity;
            let Tag { attrs, net } = tag(&obj.meta);
            let first = features.len();
            match obj.geometry {
                Geometry::Region { path } => {
                    let path = &doc.arena.paths[path as usize];
                    let rule = path.fill_rule().unwrap_or(FillRule::NonZero);
                    let contours = doc.arena.path_contours(path);
                    surfaces(&mut features, &contours, rule, pol, &attrs, accuracy)?;
                }
                Geometry::Stroke { path } => {
                    let path = &doc.arena.paths[path as usize];
                    let stroke = path.stroke().ok_or_else(|| {
                        anyhow!("artwork stroke references a path without stroke paint")
                    })?;
                    for contour in doc.arena.path_contours(path) {
                        stroke_features(&mut features, contour, stroke, pol, &attrs, accuracy)?;
                    }
                }
                Geometry::Flash {
                    aperture,
                    transform,
                } => {
                    let ap = doc.apertures.get(aperture as usize).ok_or_else(|| {
                        anyhow!("artwork flash references missing aperture {aperture}")
                    })?;
                    let basis = Affine2 {
                        m02: 0.0,
                        m12: 0.0,
                        ..transform
                    };
                    let baked = bake_aperture_basis(ap, basis);
                    let at = Point::new(transform.m02, transform.m12);
                    if let Some(symbol) = standard_symbol(&baked.shape, baked.hole_diameter) {
                        features.pad(at, &symbol, pol, &attrs);
                    } else {
                        let cs: Vec<_> = baked
                            .contours()
                            .into_iter()
                            .map(|c| c.transformed(Affine2::translation(at)))
                            .collect();
                        surfaces(&mut features, &cs, baked.fill_rule(), pol, &attrs, accuracy)?;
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
    }
    Ok(Lowered { features, nets })
}

/// The standard symbol of an axis-aligned aperture, sized in microns, or
/// `None` when only a surface images it.
fn standard_symbol(shape: &ApertureShape, hole: f64) -> Option<String> {
    let pos = |v: f64| v.is_finite() && v > 0.0;
    match *shape {
        ApertureShape::Circle { diameter: d } if pos(d) && hole < d => Some(if hole > 0.0 {
            format!("donut_r{}x{}", um(d), um(hole))
        } else {
            format!("r{}", um(d))
        }),
        _ if hole > 0.0 => None,
        ApertureShape::Rectangle {
            width: w,
            height: h,
        } if pos(w) && pos(h) => Some(format!("rect{}x{}", um(w), um(h))),
        ApertureShape::Obround {
            width: w,
            height: h,
        } if pos(w) && pos(h) => Some(format!("oval{}x{}", um(w), um(h))),
        ApertureShape::RoundRect {
            width: w,
            height: h,
            radius: r,
        } if pos(w) && pos(h) => {
            let r = r.min(w.min(h) / 2.0);
            Some(if r > 0.0 {
                format!("rect{}x{}xr{}", um(w), um(h), um(r))
            } else {
                format!("rect{}x{}", um(w), um(h))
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
    let count = |op| contour.cmds.iter().filter(|c| c.op == op).count();
    if stroke.cap != LineCap::Round
        && (!stroke.is_solid() || count(PathOp::MoveTo) > count(PathOp::Close))
    {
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
    let flattened = contour.flattened_curves(accuracy)?;
    if stroke.is_solid() {
        for seg in flattened.segments() {
            features.segment(seg, &symbol, polarity, attrs);
        }
        return Ok(());
    }
    let segments: Vec<_> = flattened.segments().collect();
    for mark in pcb_ir::geom::stroke_pattern_marks(&segments, stroke.pattern, stroke.width) {
        match mark {
            StrokePatternMark::Dash(segs) => {
                for seg in segs {
                    features.segment(seg, &symbol, polarity, attrs);
                }
            }
            StrokePatternMark::Dot(at) => {
                features.pad(at, &symbol, polarity, attrs);
            }
        }
    }
    Ok(())
}

/// ODB++ carries holes natively with no vertex cap.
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
    for shape in region::shapes_on_grid(rings, fill_rule, SURFACE_GRID_MM, usize::MAX)? {
        let polygons: Vec<_> = shape
            .iter()
            .map(|r| {
                (
                    r.iter().map(|&[x, y]| Point::new(x, y)).collect(),
                    region::ring_signed_area(r) < 0.0,
                )
            })
            .collect();
        // A pinched shape decomposes into islands sharing edges. They can
        // touch across features, but not within a single ODB++ surface.
        for island in polygons.chunk_by(|_, (_, hole)| *hole) {
            features.surface(island, polarity, attrs);
        }
    }
    Ok(())
}
