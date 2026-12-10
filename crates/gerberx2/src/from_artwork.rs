//! Lower pcb-ir artwork into an idiomatic Gerber X2 layer.
//!
//! This is the write-side mirror of [`crate::geometry::extract_document`]:
//! any artwork document annotated with [`LayerAttributes`]/[`ObjectAttributes`]
//! can be emitted as a Gerber file, regardless of which source dialect
//! produced it.

use pcb_ir::geom::GeometryAccuracy;
use std::collections::HashMap;

use crate::{
    AttributeSets, AttributeValue, Contour, ContourSegment, GerberError, GerberLayer, ObjectKind,
    Point as GerberPoint, Result, WriterAperture, WriterApertureTemplate, WriterObject,
    escape_attribute_field,
};
use pcb_ir::dialects::artwork::legalize::bake_aperture_basis;
use pcb_ir::dialects::artwork::{Aperture, ApertureShape, Geometry as ArtworkGeometry, PaintStage};
use pcb_ir::geom::path::{ContourBuf, PathOp, stroke_to_fill};
use pcb_ir::geom::region::{self, Ring};
use pcb_ir::geom::{
    Affine2, FillRule, LineCap, Point, Polarity, Segment, StrokePatternMark, StrokeStyle,
};

use crate::write::DEFAULT_GRID_MM;
const GERBER_OUTLINE_MAX_VERTICES: usize = 5000;
/// Regions are regularized on a 1 um grid, coarser than the 1 nm coordinate
/// grid: a contour that is simple only at 1 nm comes within a few nm of itself
/// and turns self-intersecting in CAM systems with a coarser internal
/// resolution (ODB++/Genesis: 2.5 nm). The Gerber spec asks for 1 um.
const REGION_GRID_MM: f64 = 0.001;

/// Gerber file-level attributes carried as artwork layer metadata.
#[derive(Debug, Clone, Default)]
pub struct LayerAttributes {
    pub file_function: Vec<String>,
    pub part: Option<Vec<String>>,
    pub file_polarity: Option<String>,
    pub same_coordinates: Option<Vec<String>>,
}

/// Gerber X2 object attributes carried as artwork object metadata.
#[derive(Debug, Clone, Default)]
pub struct ObjectAttributes {
    pub aperture_function: Option<Vec<String>>,
    pub net: Option<String>,
    pub component: Option<String>,
    pub pin: Option<String>,
    /// IPC-2581 teardrop geometry. Gerber draws it as Conductor; ODB++
    /// tags it `.tear_drop`.
    pub teardrop: bool,
    /// The IPC-2581 impedance spec a trace is routed to. Gerber has no
    /// attribute for it; ODB++ tags the trace `.imp_line`.
    pub impedance: Option<String>,
}

/// An artwork document annotated for Gerber export.
pub type ArtworkDocument = pcb_ir::dialects::artwork::Document<LayerAttributes, ObjectAttributes>;

/// Re-emit a parsed Gerber layer through the artwork IR.
///
/// This is the normalize pipeline: extract the parsed layer into artwork,
/// carry its X2 attributes across, and lower it back to idiomatic Gerber.
/// Standard source flashes survive as flashes, non-standard flashes become
/// regions, and step-repeats remain step-repeats; block instances are expanded.
pub fn normalize_layer(
    gerber: &crate::GerberX2,
    accuracy: GeometryAccuracy,
) -> Result<NormalizedLayer> {
    let annotated =
        annotate_for_export(gerber, crate::geometry::extract_document(gerber, accuracy)?);
    Ok(NormalizedLayer {
        gerber: crate::write_layer(&lower_artwork_layer(&annotated, accuracy)?)?,
        warnings: annotated.diagnostics,
    })
}

/// A layer written back as Gerber, with what its source drew that the
/// rewrite does not.
#[derive(Debug, Clone)]
pub struct NormalizedLayer {
    pub gerber: String,
    pub warnings: Vec<pcb_ir::geom::Diagnostic>,
}

/// Convert an extracted layer's interned Gerber metadata into the resolved
/// export annotations.
pub fn annotate_for_export(
    gerber: &crate::GerberX2,
    doc: crate::geometry::GerberArtworkDocument,
) -> ArtworkDocument {
    let annotate =
        |object: pcb_ir::dialects::artwork::Object<crate::geometry::GerberObjectMeta>| {
            pcb_ir::dialects::artwork::Object {
                polarity: object.polarity,
                order: object.order,
                geometry: object.geometry,
                bbox: object.bbox,
                meta: object_attributes(gerber, &object.meta),
            }
        };
    ArtworkDocument {
        apertures: doc.apertures,
        blocks: doc
            .blocks
            .into_iter()
            .map(|block| pcb_ir::dialects::artwork::Block {
                objects: block.objects.into_iter().map(annotate).collect(),
                bbox: block.bbox,
            })
            .collect(),
        layers: doc
            .layers
            .into_iter()
            .map(|layer| pcb_ir::dialects::artwork::Layer {
                name: layer.name,
                role: layer.role,
                side: layer.side,
                objects: layer.objects,
                bbox: layer.bbox,
                meta: LayerAttributes {
                    file_function: layer.meta,
                    part: file_attribute_fields(gerber, ".Part"),
                    file_polarity: file_attribute_fields(gerber, ".FilePolarity")
                        .and_then(|fields| fields.into_iter().next()),
                    same_coordinates: file_attribute_fields(gerber, ".SameCoordinates"),
                },
            })
            .collect(),
        objects: doc.objects.into_iter().map(annotate).collect(),
        arena: doc.arena,
        diagnostics: doc.diagnostics,
    }
}

pub(crate) fn file_attribute_fields(gerber: &crate::GerberX2, name: &str) -> Option<Vec<String>> {
    gerber
        .file_attributes()
        .iter()
        .find(|attribute| gerber.resolve(attribute.name) == name)
        .map(|attribute| resolve_fields(gerber, attribute))
}

fn object_attributes(
    gerber: &crate::GerberX2,
    meta: &crate::geometry::GerberObjectMeta,
) -> ObjectAttributes {
    let fields = |set, attribute: &str| {
        gerber
            .attributes(set)
            .iter()
            .find(|candidate| gerber.resolve(candidate.name) == attribute)
            .map(|attribute| resolve_fields(gerber, attribute))
    };
    // Names are free-form text here and are escaped again on the way out.
    let name = |attribute: &str, index: usize| {
        fields(meta.object_attributes, attribute)
            .and_then(|fields| fields.into_iter().nth(index))
            .map(|field| crate::unescape_attribute_field(&field))
    };
    ObjectAttributes {
        aperture_function: fields(meta.aperture_attributes, ".AperFunction"),
        net: name(".N", 0),
        component: name(".C", 0).or_else(|| name(".P", 0)),
        pin: name(".P", 1),
        teardrop: false,
        impedance: None,
    }
}

fn resolve_fields(gerber: &crate::GerberX2, attribute: &crate::types::Attribute) -> Vec<String> {
    attribute
        .fields
        .iter()
        .map(|field| gerber.resolve(*field).to_string())
        .collect()
}

pub fn lower_artwork_layer(
    layer: &ArtworkDocument,
    accuracy: GeometryAccuracy,
) -> Result<GerberLayer> {
    let layer = pcb_ir::dialects::artwork::expand_instances_preserving_grids(layer);
    let mut apertures = ApertureTable::default();
    let mut attribute_sets = AttributeSets::default();
    let mut groups = Vec::new();
    let layer_attributes = layer
        .layers
        .first()
        .map(|layer| layer.meta.clone())
        .unwrap_or_default();

    // Expansion leaves only primitives and grids of primitive-only blocks:
    // every layer object is its children imaged at each occurrence.
    for object in &layer.objects {
        let (children, polarity, occurrences) = match object.geometry {
            ArtworkGeometry::GridInstance {
                block,
                transform,
                repeat,
            } => (
                layer.blocks[block as usize].objects.as_slice(),
                object.polarity,
                grid_occurrences(transform, repeat),
            ),
            _ => (
                std::slice::from_ref(object),
                Polarity::Dark,
                vec![(Affine2::IDENTITY, None)],
            ),
        };
        for (placement, repeat) in occurrences {
            for child in children {
                let polarity = polarity.compose(child.polarity);
                let mut objects = lower_artwork_object(
                    &layer,
                    child,
                    placement,
                    polarity,
                    &mut apertures,
                    &mut attribute_sets,
                    accuracy,
                )?;
                for object in &mut objects {
                    object.repeat = repeat;
                }
                if !objects.is_empty() {
                    groups.push(GerberObjectGroup {
                        stage: child.order.stage,
                        polarity,
                        objects,
                    });
                }
            }
        }
    }
    let objects = ordered_objects(groups, &attribute_sets);

    Ok(GerberLayer {
        file_attributes: lower_layer_attributes(&layer_attributes),
        attribute_sets,
        apertures: apertures.apertures,
        objects,
        ..GerberLayer::default()
    })
}

/// A grid as Gerber images it: one step-repeated occurrence when its steps
/// run along the axes, otherwise every occurrence on its own.
fn grid_occurrences(
    placement: Affine2,
    grid: pcb_ir::dialects::artwork::GridRepeat,
) -> Vec<(Affine2, Option<crate::StepRepeat>)> {
    match gerber_step_repeat(placement, grid) {
        Some((base, repeat)) => vec![(
            base,
            (repeat.x_repeats > 1 || repeat.y_repeats > 1).then_some(repeat),
        )],
        None => grid
            .offsets()
            .map(|offset| {
                let occurrence = Affine2 {
                    m02: placement.m02 + offset.x,
                    m12: placement.m12 + offset.y,
                    ..placement
                };
                (occurrence, None)
            })
            .collect(),
    }
}

fn gerber_step_repeat(
    mut base: Affine2,
    grid: pcb_ir::dialects::artwork::GridRepeat,
) -> Option<(Affine2, crate::StepRepeat)> {
    // A zero-count axis means no occurrences at all; expansion emits nothing.
    if grid.x_count == 0 || grid.y_count == 0 {
        return None;
    }
    let mut x_repeats = 1;
    let mut y_repeats = 1;
    let mut x_step = 0.0;
    let mut y_step = 0.0;
    let mut shift = Point::ZERO;
    for (count, step) in [(grid.x_count, grid.x_step), (grid.y_count, grid.y_step)] {
        let step = Point::new(gerber_coordinate(step.x), gerber_coordinate(step.y));
        // A zero-step axis collapses to one occurrence: repeated stamps at
        // the same location are image-idempotent in either polarity.
        if count <= 1 || step == Point::ZERO {
            continue;
        }
        if step.y == 0.0 && x_repeats == 1 {
            x_repeats = count as i32;
            x_step = step.x.abs();
            if step.x < 0.0 {
                shift.x += (count - 1) as f64 * step.x;
            }
        } else if step.x == 0.0 && y_repeats == 1 {
            y_repeats = count as i32;
            y_step = step.y.abs();
            if step.y < 0.0 {
                shift.y += (count - 1) as f64 * step.y;
            }
        } else {
            return None;
        }
    }
    base.m02 += shift.x;
    base.m12 += shift.y;
    Some((
        base,
        crate::StepRepeat {
            x_repeats,
            y_repeats,
            x_step,
            y_step,
        },
    ))
}

fn lower_artwork_object(
    layer: &ArtworkDocument,
    object: &pcb_ir::dialects::artwork::Object<ObjectAttributes>,
    transform: Affine2,
    polarity: Polarity,
    apertures: &mut ApertureTable,
    attribute_sets: &mut AttributeSets,
    accuracy: GeometryAccuracy,
) -> Result<Vec<WriterObject>> {
    let attributes = attribute_sets.intern(lower_object_attributes(&object.meta));
    let aperture_function = attribute_sets.intern(lower_aperture_function(
        object.meta.aperture_function.as_deref().unwrap_or_default(),
    ));
    let mut objects = Vec::new();
    match object.geometry {
        ArtworkGeometry::Region { path } => {
            let artwork_path = &layer.arena.paths[path as usize];
            let contours = layer
                .arena
                .path_contours(artwork_path)
                .into_iter()
                .map(|contour| contour.transformed(transform))
                .collect::<Vec<_>>();
            objects.extend(region_objects(
                &contours,
                artwork_path.fill_rule().unwrap_or(FillRule::NonZero),
                polarity,
                aperture_function,
                attributes,
                accuracy,
            )?);
        }
        ArtworkGeometry::Stroke { path } => {
            let artwork_path = &layer.arena.paths[path as usize];
            let stroke = artwork_path.stroke().ok_or_else(|| {
                GerberError::InvalidStructure(
                    "artwork stroke geometry references a path without stroke paint".to_string(),
                )
            })?;
            let stroke_width = stroke.width * transform.m00.hypot(transform.m10);
            for contour in layer
                .arena
                .path_contours(artwork_path)
                .into_iter()
                .map(|contour| contour.transformed(transform))
            {
                // A draw images the round aperture at both of its ends, so
                // any other cap that shows is outlined instead.
                if stroke.cap != LineCap::Round && images_caps(&contour, stroke) {
                    let style = StrokeStyle {
                        width: stroke_width,
                        ..stroke
                    };
                    objects.extend(region_objects(
                        &stroke_to_fill(&[contour], style, accuracy)?.unwrap_or_default(),
                        FillRule::NonZero,
                        polarity,
                        aperture_function,
                        attributes,
                        accuracy,
                    )?);
                    continue;
                }
                let Some(aperture) =
                    apertures.define(Aperture::circle(stroke_width), aperture_function)?
                else {
                    continue;
                };
                let segments = contour
                    .flattened_curves(accuracy)?
                    .segments()
                    .collect::<Vec<_>>();
                for mark in
                    pcb_ir::geom::stroke_pattern_marks(&segments, stroke.pattern, stroke_width)
                {
                    match mark {
                        StrokePatternMark::Dash(segments) => {
                            objects.extend(segments.into_iter().map(|segment| {
                                WriterObject::new(
                                    lower_stroke_segment(segment, aperture),
                                    polarity,
                                    attributes,
                                )
                            }));
                        }
                        StrokePatternMark::Dot(at) => objects.push(WriterObject::new(
                            ObjectKind::Flash {
                                at: lower_point(at),
                                aperture,
                            },
                            polarity,
                            attributes,
                        )),
                    }
                }
            }
        }
        ArtworkGeometry::Flash {
            aperture,
            transform: placement,
        } => {
            let transform = transform.concat(placement);
            match apertures.flash(layer, aperture, transform, aperture_function)? {
                LoweredFlash::Empty => {}
                LoweredFlash::Aperture(aperture) => objects.push(WriterObject::new(
                    ObjectKind::Flash {
                        at: lower_point(Point::new(transform.m02, transform.m12)),
                        aperture,
                    },
                    polarity,
                    attributes,
                )),
                LoweredFlash::Region {
                    contours,
                    fill_rule,
                } => objects.extend(region_objects(
                    &contours,
                    fill_rule,
                    polarity,
                    aperture_function,
                    attributes,
                    accuracy,
                )?),
            }
        }
        ArtworkGeometry::Instance { .. } | ArtworkGeometry::GridInstance { .. } => {
            unreachable!("instance expansion leaves only primitive geometry")
        }
    }
    Ok(objects)
}

/// Whether a stroked contour shows any line end: an open subpath, or the
/// dashes of a pattern.
fn images_caps(contour: &ContourBuf, stroke: StrokeStyle) -> bool {
    let count = |op| contour.cmds.iter().filter(|cmd| cmd.op == op).count();
    !stroke.is_solid() || count(PathOp::MoveTo) > count(PathOp::Close)
}

fn lower_stroke_segment(segment: Segment, aperture: i32) -> ObjectKind {
    match segment {
        Segment::Line { start, end } => ObjectKind::Draw {
            start: lower_point(start),
            end: lower_point(end),
            aperture,
        },
        Segment::Arc(arc) => ObjectKind::Arc {
            start: lower_point(arc.start),
            end: lower_point(arc.end),
            center_offset: lower_point(Point::new(
                arc.center.x - arc.start.x,
                arc.center.y - arc.start.y,
            )),
            clockwise: arc.clockwise,
            aperture,
        },
        Segment::Ellipse(_) => {
            unreachable!("flattened curves are lines and circular arcs")
        }
    }
}

#[derive(Debug)]
struct GerberObjectGroup {
    stage: PaintStage,
    polarity: Polarity,
    objects: Vec<WriterObject>,
}

/// Emission order for commuting groups: stage first, then object attributes
/// and aperture so identical writer state runs together. A group's objects
/// all lower from one artwork object and share attributes. `rank` orders the
/// attribute sets by value, which keeps the output independent of the order
/// the sets were first seen in.
fn group_order(group: &GerberObjectGroup, rank: &[u32]) -> (PaintStage, u32, i32) {
    let first = group.objects.first();
    (
        group.stage,
        first.map_or(0, |object| rank[object.attributes as usize]),
        first.map_or(i32::MAX, |object| match object.kind {
            ObjectKind::Draw { aperture, .. }
            | ObjectKind::Arc { aperture, .. }
            | ObjectKind::Flash { aperture, .. } => aperture,
            ObjectKind::Region { .. } => i32::MAX,
        }),
    )
}

fn ordered_objects(
    groups: Vec<GerberObjectGroup>,
    attribute_sets: &AttributeSets,
) -> Vec<WriterObject> {
    let sets = attribute_sets.sets();
    let mut by_value = (0..sets.len() as u32).collect::<Vec<_>>();
    by_value.sort_by_key(|&id| &sets[id as usize]);
    let mut rank = vec![0; sets.len()];
    for (position, &id) in by_value.iter().enumerate() {
        rank[id as usize] = position as u32;
    }

    // Dark paint commutes with dark paint and clear with clear, but not
    // across a polarity change: stage ordering (fills before pads) may only
    // permute groups within each maximal same-polarity run. Within a stage
    // the same commutativity lets groups cluster by object attributes and
    // aperture, so the writer's attribute and tool state changes as rarely
    // as possible. Final cutouts are terminal by definition and emit after
    // everything.
    let (cutouts, mut painted): (Vec<_>, Vec<_>) = groups
        .into_iter()
        .partition(|group| group.stage == PaintStage::FinalCutout);
    for run in painted.chunk_by_mut(|a, b| a.polarity == b.polarity) {
        run.sort_by_key(|group| group_order(group, &rank));
    }
    painted
        .into_iter()
        .chain(cutouts)
        .flat_map(|group| group.objects)
        .collect()
}

#[derive(Default)]
struct ApertureTable {
    /// Codes by template and the attribute set carrying the aperture function.
    by_key: HashMap<(ApertureTemplateKey, u32), i32>,
    apertures: Vec<WriterAperture>,
}

enum LoweredFlash {
    Empty,
    Aperture(i32),
    Region {
        contours: Vec<ContourBuf>,
        fill_rule: FillRule,
    },
}

impl From<Option<i32>> for LoweredFlash {
    fn from(aperture: Option<i32>) -> Self {
        aperture.map_or(Self::Empty, Self::Aperture)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ApertureTemplateKey {
    /// A source aperture under one linear basis. The layer is immutable
    /// and the accuracy fixed for this table, so a hit skips all preparation.
    Source { aperture: u32, basis: [i64; 4] },
    /// A standard template's letter, its parameters and its hole.
    Standard(char, [i64; 3], i64),
}

impl ApertureTable {
    /// The aperture imaging `source` under the linear part of `transform`,
    /// or `None` when it images nothing.
    ///
    /// Gerber's own `%LR`/`%LM`/`%LS` are never used: JLCPCB shifts
    /// off-origin custom apertures under `%LR`, so every basis is baked
    /// into the definition.
    fn flash(
        &mut self,
        layer: &ArtworkDocument,
        source: u32,
        transform: Affine2,
        function: u32,
    ) -> Result<LoweredFlash> {
        let basis = Affine2 {
            m02: 0.0,
            m12: 0.0,
            ..transform
        };
        let key = (
            ApertureTemplateKey::Source {
                aperture: source,
                // Composed placements of one orientation differ in their
                // last bits; a nano-scale basis grid reunites them.
                basis: [basis.m00, basis.m01, basis.m10, basis.m11]
                    .map(|value| (value * 1e9).round() as i64),
            },
            function,
        );
        if let Some(code) = self.by_key.get(&key) {
            return Ok(LoweredFlash::Aperture(*code));
        }
        let aperture = layer.apertures.get(source as usize).ok_or_else(|| {
            GerberError::InvalidStructure(format!(
                "artwork flash references missing aperture {source}"
            ))
        })?;
        let lowered = self.define_transformed(aperture, transform, function)?;
        if let LoweredFlash::Aperture(code) = &lowered {
            self.by_key.insert(key, *code);
        }
        Ok(lowered)
    }

    /// Use a standard Gerber flash when the transformed shape remains a
    /// circle, rectangle, obround or regular polygon. Everything else is an
    /// explicit region so the file never depends on aperture-macro support.
    fn define_transformed(
        &mut self,
        aperture: &Aperture,
        transform: Affine2,
        function: u32,
    ) -> Result<LoweredFlash> {
        let bounds = aperture.bbox();
        if !bounds.is_valid() {
            return Err(GerberError::InvalidStructure(format!(
                "cannot export malformed Gerber aperture {:?}",
                aperture.shape
            )));
        }
        if bounds.is_empty() || bounds.width() == 0.0 || bounds.height() == 0.0 {
            return Ok(LoweredFlash::Empty);
        }
        let basis = Affine2 {
            m02: 0.0,
            m12: 0.0,
            ..transform
        };
        let baked = bake_aperture_basis(aperture, basis);
        match baked.shape {
            ApertureShape::Circle { .. }
            | ApertureShape::Rectangle { .. }
            | ApertureShape::Obround { .. }
            | ApertureShape::Polygon { .. } => self.define(baked, function).map(Into::into),
            ApertureShape::RoundRect { .. } | ApertureShape::Contour { .. } => {
                Ok(region_flash(aperture, transform))
            }
        }
    }

    /// Define an aperture, reusing an identical definition. An aperture
    /// without area defines nothing: it paints nothing here, as a zero-width
    /// stroke or an empty flash does in every other consumer.
    ///
    /// Only Gerber's four standard templates reach this table. Every other
    /// flash is lowered as a region by the caller.
    fn define(&mut self, aperture: Aperture, function: u32) -> Result<Option<i32>> {
        let bounds = aperture.bbox();
        if !bounds.is_valid() {
            return Err(GerberError::InvalidStructure(format!(
                "cannot export malformed Gerber aperture {:?}",
                aperture.shape
            )));
        }
        if bounds.is_empty() || bounds.width() == 0.0 || bounds.height() == 0.0 {
            return Ok(None);
        }
        let hole_diameter = (aperture.hole_diameter > 0.0).then_some(aperture.hole_diameter);
        let standard = |letter, parameters: [f64; 3]| {
            ApertureTemplateKey::Standard(
                letter,
                parameters.map(quantize_mm),
                hole_diameter.map_or(0, quantize_mm),
            )
        };
        let (template_key, template) = match aperture.shape {
            ApertureShape::Circle { diameter } => (
                standard('C', [diameter, 0.0, 0.0]),
                WriterApertureTemplate::Circle {
                    diameter,
                    hole_diameter,
                },
            ),
            ApertureShape::Rectangle { width, height } => (
                standard('R', [width, height, 0.0]),
                WriterApertureTemplate::Rectangle {
                    width,
                    height,
                    hole_diameter,
                },
            ),
            ApertureShape::Obround { width, height } => (
                standard('O', [width, height, 0.0]),
                WriterApertureTemplate::Obround {
                    width,
                    height,
                    hole_diameter,
                },
            ),
            ApertureShape::Polygon {
                diameter,
                vertices,
                rotation_degrees,
            } => (
                standard('P', [diameter, f64::from(vertices), rotation_degrees]),
                WriterApertureTemplate::Polygon {
                    outer_diameter: diameter,
                    vertices: vertices as i32,
                    rotation_degrees: Some(rotation_degrees),
                    hole_diameter,
                },
            ),
            ApertureShape::RoundRect { .. } | ApertureShape::Contour { .. } => {
                return Err(GerberError::InvalidStructure(
                    "non-standard apertures must lower as Gerber regions".to_string(),
                ));
            }
        };
        let key = (template_key, function);
        if let Some(code) = self.by_key.get(&key) {
            return Ok(Some(*code));
        }
        let code = 10 + self.apertures.len() as i32;
        self.by_key.insert(key, code);
        self.apertures.push(WriterAperture {
            code,
            template,
            attributes: function,
        });
        Ok(Some(code))
    }
}

fn region_flash(aperture: &Aperture, transform: Affine2) -> LoweredFlash {
    LoweredFlash::Region {
        contours: aperture
            .contours()
            .into_iter()
            .map(|contour| contour.transformed(transform))
            .collect(),
        fill_rule: aperture.fill_rule(),
    }
}

fn lower_layer_attributes(attributes: &LayerAttributes) -> Vec<AttributeValue> {
    let file_polarity = attributes.file_polarity.clone();
    [
        (".FileFunction", Some(attributes.file_function.clone())),
        (".Part", attributes.part.clone()),
        (
            ".FilePolarity",
            file_polarity.map(|polarity| vec![polarity]),
        ),
        (".SameCoordinates", attributes.same_coordinates.clone()),
    ]
    .into_iter()
    .filter_map(|(name, fields)| Some(AttributeValue::new(name, fields?)))
    .collect()
}

fn region_objects(
    contours: &[ContourBuf],
    fill_rule: FillRule,
    polarity: Polarity,
    aperture_attributes: u32,
    attributes: u32,
    accuracy: GeometryAccuracy,
) -> Result<Vec<WriterObject>> {
    Ok(prepare_on_grid(contours, fill_rule, accuracy)?
        .iter()
        .map(|ring| WriterObject {
            aperture_attributes,
            ..WriterObject::new(
                ObjectKind::Region {
                    contours: vec![lower_ring(ring)],
                },
                polarity,
                attributes,
            )
        })
        .collect())
}

/// Quantize a filled set onto the Gerber grid as simple additive polygons.
fn prepare_on_grid(
    payloads: &[ContourBuf],
    fill_rule: FillRule,
    accuracy: GeometryAccuracy,
) -> Result<Vec<Ring>> {
    // The grid overlay is the only regularization: it resolves the fill rule
    // on the coordinates the file will actually carry.
    let (rings, uncertainty_mm) = region::flatten_within(payloads, accuracy)?;
    accuracy.check(uncertainty_mm + region::grid_rounding_error(REGION_GRID_MM))?;
    region::decompose_on_grid(
        rings,
        fill_rule,
        REGION_GRID_MM,
        GERBER_OUTLINE_MAX_VERTICES,
    )
    .map_err(|error| GerberError::InvalidStructure(error.to_string()))
}

fn lower_ring(ring: &Ring) -> Contour {
    let point = |&[x, y]: &[f64; 2]| GerberPoint { x, y };
    Contour {
        segments: ring
            .iter()
            .zip(ring.iter().cycle().skip(1))
            .map(|(start, end)| ContourSegment::Line {
                start: point(start),
                end: point(end),
            })
            .collect(),
    }
}

fn lower_object_attributes(attributes: &ObjectAttributes) -> Vec<AttributeValue> {
    let mut values = Vec::new();
    if let Some(component) = &attributes.component {
        values.push(AttributeValue::new(
            ".C",
            [escape_attribute_field(component)],
        ));
    }
    if let (Some(component), Some(pin)) = (&attributes.component, &attributes.pin) {
        values.push(AttributeValue::new(
            ".P",
            [
                escape_attribute_field(component),
                escape_attribute_field(pin),
            ],
        ));
    }
    if let Some(net) = &attributes.net {
        values.push(AttributeValue::new(".N", [escape_attribute_field(net)]));
    }
    values
}

fn lower_aperture_function(function: &[String]) -> Vec<AttributeValue> {
    (!function.is_empty())
        .then(|| AttributeValue::new(".AperFunction", function.iter().cloned()))
        .into_iter()
        .collect()
}

fn lower_point(point: Point) -> GerberPoint {
    GerberPoint {
        x: point.x,
        y: point.y,
    }
}

fn quantize_mm(value: f64) -> i64 {
    region::grid_coordinate(value, DEFAULT_GRID_MM)
}

fn gerber_coordinate(value: f64) -> f64 {
    quantize_mm(value) as f64 * DEFAULT_GRID_MM
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::GerberArtworkDocument;
    use pcb_ir::dialects::artwork::{
        Document, GridRepeat, Layer as ArtworkLayer, Object as ArtworkObject,
    };
    use pcb_ir::dialects::{LayerRole, Side};
    use pcb_ir::geom::path::PathCmd;
    use pcb_ir::geom::{BBox, ContourSet, Mirror, Paint, Resolution, Span};

    fn copper_layer(artwork: &mut ArtworkDocument, meta: LayerAttributes) -> u32 {
        artwork.push_layer(ArtworkLayer {
            name: "F.Cu".to_string(),
            role: LayerRole::Copper,
            side: Side::Top,
            objects: Span::EMPTY,
            bbox: BBox::empty(),
            meta,
        })
    }

    /// An empty document with one copper layer.
    fn copper_artwork() -> (ArtworkDocument, u32) {
        let mut artwork = ArtworkDocument::new();
        let layer = copper_layer(&mut artwork, LayerAttributes::default());
        (artwork, layer)
    }

    fn painted(
        artwork: &mut ArtworkDocument,
        polarity: Polarity,
        paint: Paint,
        contours: Vec<ContourBuf>,
    ) -> ArtworkObject<ObjectAttributes> {
        let path = artwork.push_path(paint, contours);
        ArtworkObject {
            geometry: if paint.stroke().is_some() {
                ArtworkGeometry::Stroke { path }
            } else {
                ArtworkGeometry::Region { path }
            },
            bbox: artwork.path_bbox(path),
            ..ArtworkObject::new(polarity, ArtworkGeometry::Region { path })
        }
    }

    fn push_region(
        artwork: &mut ArtworkDocument,
        layer: u32,
        polarity: Polarity,
        rule: FillRule,
        contours: Vec<ContourBuf>,
    ) {
        let object = painted(artwork, polarity, Paint::Fill { rule }, contours);
        artwork.push_object(layer, object);
    }

    fn flash(
        polarity: Polarity,
        aperture: u32,
        transform: Affine2,
    ) -> ArtworkObject<ObjectAttributes> {
        ArtworkObject::new(
            polarity,
            ArtworkGeometry::Flash {
                aperture,
                transform,
            },
        )
    }

    fn contour_aperture(
        artwork: &mut ArtworkDocument,
        outline: ContourBuf,
        fill_rule: FillRule,
    ) -> u32 {
        artwork.push_aperture(Aperture::solid(ApertureShape::Contour {
            outline,
            fill_rule,
        }))
    }

    fn lower(artwork: &ArtworkDocument) -> GerberLayer {
        lower_artwork_layer(artwork, GeometryAccuracy::default()).expect("lower artwork")
    }

    /// Write `layer`, have the MakerPnP `gerber_parser` crate accept it as an
    /// independent syntax oracle, and read it back.
    fn reread(layer: &GerberLayer) -> (String, GerberArtworkDocument) {
        let text = crate::write_layer(layer).expect("serialize Gerber");
        let reader = std::io::BufReader::new(text.as_bytes());
        if let Err((_, error)) = gerber_parser::parse(reader) {
            panic!("external gerber_parser rejected our output: {error:?}\n---\n{text}");
        }
        let parsed = crate::GerberX2::parse(&text).expect("parse Gerber");
        let geometry = crate::geometry::extract_document(&parsed, GeometryAccuracy::default())
            .expect("extract Gerber geometry");
        (text, geometry)
    }

    fn parsed_area(layer: &GerberLayer) -> f64 {
        pcb_ir::dialects::artwork::compare::summarize(&reread(layer).1, Resolution::default())
            .unwrap()
            .area_mm2
    }

    /// The composed image of a document's first layer.
    fn image<L: Clone, O: Clone>(doc: &Document<L, O>) -> ContourSet {
        pcb_ir::dialects::artwork::compose_layer_image(doc, Resolution::default()).unwrap()
    }

    /// Area by which two documents' images differ.
    fn image_difference<LA: Clone, OA: Clone, LB: Clone, OB: Clone>(
        a: &Document<LA, OA>,
        b: &Document<LB, OB>,
    ) -> f64 {
        let (a, b) = (image(a), image(b));
        a.difference(&b).unwrap().area() + b.difference(&a).unwrap().area()
    }

    fn is_single_contour_region(object: &WriterObject) -> bool {
        matches!(&object.kind, ObjectKind::Region { contours } if contours.len() == 1)
    }

    fn assert_strict_simple_rings(rings: &[Ring]) {
        for ring in rings {
            assert!(ring.len() >= 3);
            for (index, point) in ring.iter().enumerate() {
                assert!(!ring[..index].contains(point), "ring repeats a coordinate");
            }
            for index in 0..ring.len() {
                assert_ne!(ring[index], ring[(index + 1) % ring.len()], "zero edge");
            }
            // The small regression fixtures use integer-grid straight edges;
            // a simple ring may only intersect an adjacent edge at its endpoint.
            for a in 0..ring.len() {
                for b in (a + 1)..ring.len() {
                    if b == a + 1 || (a == 0 && b + 1 == ring.len()) {
                        continue;
                    }
                    let [a0, a1] = [ring[a], ring[(a + 1) % ring.len()]];
                    let [b0, b1] = [ring[b], ring[(b + 1) % ring.len()]];
                    let orient = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| {
                        (q[0] - p[0]) * (r[1] - p[1]) - (q[1] - p[1]) * (r[0] - p[0])
                    };
                    let on_segment = |p: [f64; 2], q: [f64; 2], r: [f64; 2]| {
                        orient(p, q, r) == 0.0
                            && r[0] >= p[0].min(q[0])
                            && r[0] <= p[0].max(q[0])
                            && r[1] >= p[1].min(q[1])
                            && r[1] <= p[1].max(q[1])
                    };
                    let [o1, o2, o3, o4] = [
                        orient(a0, a1, b0),
                        orient(a0, a1, b1),
                        orient(b0, b1, a0),
                        orient(b0, b1, a1),
                    ];
                    let crosses = (o1 * o2 < 0.0 && o3 * o4 < 0.0)
                        || on_segment(a0, a1, b0)
                        || on_segment(a0, a1, b1)
                        || on_segment(b0, b1, a0)
                        || on_segment(b0, b1, a1);
                    assert!(!crosses, "non-adjacent edges intersect");
                }
            }
        }
    }

    /// Decompose `payloads` under the even-odd rule into strictly simple
    /// rings, and the layer imaging them as one region.
    fn even_odd_region_layer(payloads: &[ContourBuf]) -> (Vec<Ring>, GerberLayer) {
        let rings =
            prepare_on_grid(payloads, FillRule::EvenOdd, GeometryAccuracy::default()).unwrap();
        assert_strict_simple_rings(&rings);
        let contours = rings.iter().map(lower_ring).collect();
        let layer = GerberLayer {
            objects: vec![WriterObject::dark(ObjectKind::Region { contours })],
            ..GerberLayer::default()
        };
        (rings, layer)
    }

    fn region_vertex_counts(layer: &GerberLayer) -> Vec<usize> {
        layer
            .objects
            .iter()
            .flat_map(|object| match &object.kind {
                ObjectKind::Region { contours } => contours.as_slice(),
                _ => &[],
            })
            .map(|contour| contour.segments.len())
            .collect()
    }

    #[test]
    fn regions_snap_to_the_region_grid_and_draws_keep_output_precision() {
        // Independent expectations on both sides of a rounding boundary.
        // Regions land on whole micrometres; draws keep the nanometre output
        // grid. Whole-grid translations retain width.
        for (source, expected_um, expected) in [
            (102.290499, 102290_i64, 102290499_i64),
            (-102.290499, -102290, -102290499),
            (1.0004, 1000, 1000400),
            (1.0006, 1001, 1000600),
            (-1.0004, -1000, -1000400),
            (-1.0006, -1001, -1000600),
        ] {
            for translation in [-1_i64, 0, 1] {
                let x = source + translation as f64 * 1e-3;
                let expected_um = expected_um + translation;
                let rings = prepare_on_grid(
                    &[rect_payload(x, x, x + 0.003, x + 0.007)],
                    FillRule::NonZero,
                    GeometryAccuracy::default(),
                )
                .unwrap();
                assert_eq!(rings.len(), 1);
                let mut actual: Vec<_> = rings[0]
                    .iter()
                    .map(|p| ((p[0] * 1e6).round() as i64, (p[1] * 1e6).round() as i64))
                    .collect();
                actual.sort();
                let e = expected_um * 1000;
                assert_eq!(
                    actual,
                    [(e, e), (e, e + 7000), (e + 3000, e), (e + 3000, e + 7000)],
                    "source {source}, translation {translation}"
                );
                let x = source + translation as f64 * 1e-6;
                let expected = expected + translation;
                let layer = GerberLayer {
                    apertures: vec![WriterAperture {
                        code: 10,
                        template: WriterApertureTemplate::Circle {
                            diameter: 0.1,
                            hole_diameter: None,
                        },
                        attributes: AttributeSets::EMPTY,
                    }],
                    objects: vec![WriterObject::dark(ObjectKind::Draw {
                        start: GerberPoint { x, y: x },
                        end: GerberPoint {
                            x: x + 0.000003,
                            y: x + 0.000007,
                        },
                        aperture: 10,
                    })],
                    ..GerberLayer::default()
                };
                let (text, _) = reread(&layer);
                assert!(
                    text.contains(&format!("X{expected}Y{expected}D02*")),
                    "{text}"
                );
                assert!(
                    text.contains(&format!("X{}Y{}D01*", expected + 3, expected + 7)),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn grid_preparation_rejects_subgrid_budgets() {
        let contour = rect_payload(0.0001, 0.0001, 0.0002, 0.0002);
        for (budget, accepted) in [(0.0001, false), (0.0007075, false), (0.000708, true)] {
            assert_eq!(
                prepare_on_grid(
                    std::slice::from_ref(&contour),
                    FillRule::NonZero,
                    GeometryAccuracy::new(budget).unwrap()
                )
                .is_ok(),
                accepted,
                "budget {budget}"
            );
        }
    }

    #[test]
    fn source_contour_regions_preserve_placement_function_basis_and_errors() {
        let accuracy = GeometryAccuracy::default();
        let mut artwork = ArtworkDocument::new();
        let outline = rect_payload(1.0, 0.0, 2.0, 0.5);
        let source = contour_aperture(&mut artwork, outline.clone(), FillRule::EvenOdd);
        let mut uncertain = outline;
        uncertain.uncertainty_mm = 1.0;
        let invalid = contour_aperture(&mut artwork, uncertain, FillRule::EvenOdd);
        let mut table = ApertureTable::default();
        let mut flash = flash(Polarity::Dark, source, Affine2::IDENTITY);
        let lower = |object: &ArtworkObject<ObjectAttributes>, basis, table: &mut ApertureTable| {
            lower_artwork_object(
                &artwork,
                object,
                basis,
                Polarity::Dark,
                table,
                &mut AttributeSets::default(),
                accuracy,
            )
        };
        let bounds = |objects: &[WriterObject]| {
            let mut bounds = [
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ];
            for object in objects {
                let ObjectKind::Region { contours } = &object.kind else {
                    panic!("expected only regions");
                };
                for segment in contours.iter().flat_map(|contour| &contour.segments) {
                    let (start, end) = match segment {
                        ContourSegment::Line { start, end }
                        | ContourSegment::Arc { start, end, .. } => (start, end),
                    };
                    for point in [start, end] {
                        bounds[0] = bounds[0].min(point.x);
                        bounds[1] = bounds[1].min(point.y);
                        bounds[2] = bounds[2].max(point.x);
                        bounds[3] = bounds[3].max(point.y);
                    }
                }
            }
            bounds
        };
        let first = lower(&flash, Affine2::IDENTITY, &mut table).unwrap();
        assert_eq!(bounds(&first), [1.0, 0.0, 2.0, 0.5]);
        assert!(table.apertures.is_empty());
        let translated = lower(
            &flash,
            Affine2::translation(Point::new(100_000.000_3, -10_000.000_2)),
            &mut table,
        )
        .unwrap();
        assert_eq!(
            bounds(&translated),
            // Region contours carry whole micrometres.
            [100_001.0, -10_000.0, 100_002.0, -9_999.5]
        );

        // A region carries the source aperture function directly.
        flash.meta.aperture_function = Some(vec!["SMDPad".into()]);
        let attributed = lower(&flash, Affine2::IDENTITY, &mut table).unwrap();
        assert!(
            attributed
                .iter()
                .all(|object| object.aperture_attributes != AttributeSets::EMPTY)
        );
        flash.meta.aperture_function = None;
        // A non-similarity basis is baked directly into each region.
        let scaled = lower(
            &flash,
            Affine2 {
                m00: 2.0,
                ..Affine2::IDENTITY
            },
            &mut table,
        )
        .unwrap();
        assert_eq!(bounds(&scaled), [2.0, 0.0, 4.0, 0.5]);

        // A different source ID with the same coordinates must still validate
        // its inherited uncertainty; failures must not register an aperture.
        flash.geometry = ArtworkGeometry::Flash {
            aperture: invalid,
            transform: Affine2::IDENTITY,
        };
        assert!(lower(&flash, Affine2::IDENTITY, &mut table).is_err());
        assert!(!table.by_key.contains_key(&(
            ApertureTemplateKey::Source {
                aperture: invalid,
                basis: [1_000_000_000, 0, 0, 1_000_000_000],
            },
            AttributeSets::EMPTY,
        )));
        // A new export/table must check its own, finer accuracy budget.
        flash.geometry = ArtworkGeometry::Flash {
            aperture: source,
            transform: Affine2::IDENTITY,
        };
        assert!(
            lower_artwork_object(
                &artwork,
                &flash,
                Affine2::IDENTITY,
                Polarity::Dark,
                &mut ApertureTable::default(),
                &mut AttributeSets::default(),
                GeometryAccuracy::new(0.0000001).unwrap(),
            )
            .is_err()
        );
    }

    #[test]
    fn object_attributes_escape_names_and_need_a_component_for_a_pin() {
        let lower = |net: Option<&str>, component: Option<&str>, pin: Option<&str>| {
            lower_object_attributes(&ObjectAttributes {
                aperture_function: None,
                net: net.map(str::to_string),
                component: component.map(str::to_string),
                pin: pin.map(str::to_string),
                teardrop: false,
                impedance: None,
            })
            .into_iter()
            .map(|attribute| format!("{}={}", attribute.name, attribute.fields.join(",")))
            .collect::<Vec<_>>()
        };
        assert_eq!(
            lower(Some("PWR_RST*,A%B"), None, None),
            [".N=PWR_RST\\u002A\\u002CA\\u0025B"]
        );
        assert_eq!(lower(None, Some("U1"), Some("1")), [".C=U1", ".P=U1,1"]);
        assert!(lower(None, None, Some("1")).is_empty());
    }

    #[test]
    fn normalizing_keeps_escaped_names_escaped_once() {
        let source = "%FSLAX26Y26*%%MOMM*%%ADD10C,1*%D10*%TO.N,\\u00B5C\\u005CRST*%X0Y0D03*M02*";
        let normalized = normalize_layer(
            &crate::GerberX2::parse(source).unwrap(),
            GeometryAccuracy::default(),
        )
        .unwrap()
        .gerber;
        assert!(
            normalized.contains("%TO.N,\\u00B5C\\u005CRST*%"),
            "{normalized}"
        );
    }

    #[test]
    fn lowering_bakes_off_origin_contours_into_attributed_regions() {
        let mut artwork = ArtworkDocument::new();
        let aperture = contour_aperture(
            &mut artwork,
            polygon_payload([
                Point::new(1.0, 0.0),
                Point::new(2.0, 0.0),
                Point::new(1.0, 0.5),
            ]),
            FillRule::NonZero,
        );
        let layer = copper_layer(
            &mut artwork,
            LayerAttributes {
                file_function: vec!["Copper".to_string(), "L2".to_string(), "Bot".to_string()],
                part: Some(vec!["Single".to_string()]),
                file_polarity: Some("Positive".to_string()),
                same_coordinates: Some(Vec::new()),
            },
        );
        let mut pad = flash(
            Polarity::Dark,
            aperture,
            Affine2::placement(Point::new(10.0, 20.0), 90.0, Mirror::NONE, 1.0),
        );
        pad.meta.aperture_function = Some(vec!["SMDPad".to_string(), "CuDef".to_string()]);
        artwork.push_object(layer, pad);
        pcb_ir::dialects::artwork::normalize_bounds(&mut artwork);

        let (gerber, _) = reread(&lower(&artwork));
        assert!(!gerber.contains("%LR"));
        assert!(!gerber.contains("%LM"));
        assert!(!gerber.contains("%LS"));
        assert_eq!(gerber.matches("D03*").count(), 0);
        assert_eq!(gerber.matches("G36*").count(), 1);
        assert!(gerber.contains("%TA.AperFunction,SMDPad,CuDef*%"));
    }

    #[test]
    fn nonstandard_flashes_use_regions_with_geometry_polarity_and_x2_metadata() {
        let (mut artwork, layer) = copper_artwork();
        push_region(
            &mut artwork,
            layer,
            Polarity::Dark,
            FillRule::NonZero,
            vec![rect_payload(-8.0, -6.0, 8.0, 6.0)],
        );
        let shapes = [
            ApertureShape::Rectangle {
                width: 3.0,
                height: 1.1,
            },
            ApertureShape::Obround {
                width: 3.2,
                height: 0.8,
            },
            ApertureShape::RoundRect {
                width: 2.8,
                height: 1.6,
                radius: 0.3,
            },
        ];
        for (shape, center, rotation, polarity) in [
            (
                shapes[0].clone(),
                Point::new(-4.0, 0.0),
                37.0,
                Polarity::Clear,
            ),
            (
                shapes[1].clone(),
                Point::new(0.0, 0.0),
                -28.0,
                Polarity::Clear,
            ),
            (
                shapes[2].clone(),
                Point::new(4.0, 0.0),
                17.0,
                Polarity::Clear,
            ),
            (shapes[2].clone(), Point::new(0.0, 3.0), 0.0, Polarity::Dark),
        ] {
            let aperture = artwork.push_aperture(Aperture::solid(shape));
            let mut object = flash(
                polarity,
                aperture,
                Affine2::placement(center, rotation, Mirror::NONE, 1.0),
            );
            object.meta.aperture_function = Some(vec!["SMDPad".to_string(), "CuDef".to_string()]);
            object.meta.net = Some("N1".to_string());
            artwork.push_object(layer, object);
        }
        pcb_ir::dialects::artwork::normalize_bounds(&mut artwork);

        let gerber = lower(&artwork);
        let (text, parsed) = reread(&gerber);
        assert_eq!(text.matches("D03*").count(), 0);
        assert_eq!(text.matches("G36*").count(), 5);
        assert!(!text.contains("%AM"));
        assert!(text.contains("%TA.AperFunction,SMDPad,CuDef*%"));
        assert!(text.contains("%TO.N,N1*%"));

        let difference = image_difference(&artwork, &parsed);
        assert!(
            difference < 0.005,
            "symmetric difference was {difference} mm²"
        );
        let source = image(&artwork);
        let candidate = image(&parsed);
        for (source, candidate) in [
            (source.bbox.min.x, candidate.bbox.min.x),
            (source.bbox.min.y, candidate.bbox.min.y),
            (source.bbox.max.x, candidate.bbox.max.x),
            (source.bbox.max.y, candidate.bbox.max.y),
        ] {
            assert!((source - candidate).abs() <= 1e-6);
        }
    }

    #[test]
    fn arbitrary_contours_use_attributed_regions_without_macros() {
        let (mut artwork, layer) = copper_artwork();
        for (points, center) in [
            (
                [
                    Point::new(-1.0, -0.5),
                    Point::new(1.2, -0.4),
                    Point::new(0.1, 0.9),
                ],
                Point::new(-3.0, 0.0),
            ),
            (
                [
                    Point::new(-0.8, -0.7),
                    Point::new(1.0, -0.2),
                    Point::new(-0.2, 1.1),
                ],
                Point::new(3.0, 0.0),
            ),
        ] {
            let aperture =
                contour_aperture(&mut artwork, polygon_payload(points), FillRule::NonZero);
            let mut object = flash(Polarity::Dark, aperture, Affine2::translation(center));
            object.meta.aperture_function = Some(vec!["SMDPad".into(), "CuDef".into()]);
            object.meta.net = Some("N1".into());
            artwork.push_object(layer, object);
        }
        pcb_ir::dialects::artwork::normalize_bounds(&mut artwork);

        let gerber = lower(&artwork);
        let (text, parsed) = reread(&gerber);
        assert!(gerber.apertures.is_empty());
        assert_eq!(gerber.objects.len(), 2);
        assert!(
            gerber
                .objects
                .iter()
                .all(|object| matches!(object.kind, ObjectKind::Region { .. }))
        );
        assert!(!text.contains("%AM"));
        assert!(!text.contains("D03*"));
        assert_eq!(text.matches("G36*").count(), 2);
        assert!(text.contains("%TA.AperFunction,SMDPad,CuDef*%"));
        assert!(text.contains("%TO.N,N1*%"));
        let difference = image_difference(&artwork, &parsed);
        assert!(
            difference < 1e-6,
            "symmetric difference was {difference} mm²"
        );
    }

    #[test]
    fn holed_round_rect_uses_an_attributed_region_without_losing_the_hole() {
        let (mut artwork, layer) = copper_artwork();
        let aperture = artwork.push_aperture(Aperture {
            shape: ApertureShape::RoundRect {
                width: 3.0,
                height: 2.0,
                radius: 0.4,
            },
            hole_diameter: 0.6,
        });
        let mut object = flash(
            Polarity::Dark,
            aperture,
            Affine2::placement(Point::new(4.0, 5.0), 23.0, Mirror::NONE, 1.0),
        );
        object.meta.aperture_function = Some(vec!["ComponentPad".into()]);
        artwork.push_object(layer, object);
        pcb_ir::dialects::artwork::normalize_bounds(&mut artwork);

        let gerber = lower(&artwork);
        let (text, parsed) = reread(&gerber);
        assert!(gerber.apertures.is_empty());
        assert!(!text.contains("D03*"));
        assert!(text.contains("G36*"));
        assert!(text.contains("%TA.AperFunction,ComponentPad*%"));
        let difference = image_difference(&artwork, &parsed);
        assert!(
            difference < 0.005,
            "symmetric difference was {difference} mm²"
        );
    }

    #[test]
    fn repeated_translated_regions_remain_expanded() {
        let (mut artwork, layer) = copper_artwork();
        for offset in [0.0, 20.0] {
            let rect = clockwise_rect_payload(offset, 0.0, offset + 10.0, 10.0);
            push_region(
                &mut artwork,
                layer,
                Polarity::Dark,
                FillRule::NonZero,
                vec![rect],
            );
        }

        let gerber = lower(&artwork);
        assert!(gerber.objects.iter().all(is_single_contour_region));
        let (contents, _) = reread(&gerber);
        assert!(!contents.contains("%ABD"));
        assert!(!contents.contains("%AM"));
        assert!((parsed_area(&gerber) - 200.0).abs() < 0.001);
    }

    #[test]
    fn overlapping_clear_regions_remain_independent() {
        let (mut artwork, layer) = copper_artwork();
        for (polarity, (min_x, min_y, max_x, max_y)) in [
            (Polarity::Dark, (0.0, 0.0, 10.0, 10.0)),
            (Polarity::Clear, (1.0, 1.0, 7.0, 7.0)),
            (Polarity::Clear, (4.0, 3.0, 9.0, 8.0)),
        ] {
            let rect = rect_payload(min_x, min_y, max_x, max_y);
            push_region(&mut artwork, layer, polarity, FillRule::NonZero, vec![rect]);
        }

        let gerber = lower(&artwork);
        let clear_regions = gerber
            .objects
            .iter()
            .filter(|object| object.polarity == Polarity::Clear && is_single_contour_region(object))
            .count();
        assert_eq!(clear_regions, 2);
        assert!((parsed_area(&gerber) - image(&artwork).area()).abs() < 0.001);
    }

    #[test]
    fn nested_clear_regions_expand_without_aperture_blocks() {
        let (mut artwork, layer) = copper_artwork();
        let source_block = artwork.push_block();
        for (polarity, contour) in [
            (Polarity::Dark, rect_payload(0.0, 0.0, 10.0, 4.0)),
            (Polarity::Clear, circle_payload(Point::new(2.0, 2.0), 1.0)),
            (Polarity::Clear, circle_payload(Point::new(6.0, 2.0), 1.0)),
        ] {
            let rule = FillRule::NonZero;
            let object = painted(&mut artwork, polarity, Paint::Fill { rule }, vec![contour]);
            artwork.push_block_object(source_block, object);
        }
        artwork.push_object(
            layer,
            ArtworkObject::new(
                Polarity::Dark,
                ArtworkGeometry::Instance {
                    block: source_block,
                    transform: Affine2::placement(Point::new(20.0, 30.0), 90.0, Mirror::Y, 1.0),
                },
            ),
        );

        let gerber = lower(&artwork);
        assert!(gerber.objects.iter().all(|object| {
            matches!(
                &object.kind,
                ObjectKind::Region { contours }
                    if contours.iter().all(|contour| contour.segments.iter().all(
                        |segment| matches!(segment, ContourSegment::Line { .. })
                    ))
            )
        }));

        let (contents, geometry) = reread(&gerber);
        assert!(!contents.contains("%ABD"));
        let symmetric_difference = image_difference(&artwork, &geometry);
        assert!(symmetric_difference < 0.01, "{symmetric_difference}");
    }

    fn open_stroke(
        artwork: &mut ArtworkDocument,
        width: f64,
        cap: LineCap,
    ) -> ArtworkObject<ObjectAttributes> {
        painted(
            artwork,
            Polarity::Dark,
            Paint::Stroke(StrokeStyle::new(width, cap)),
            vec![ContourBuf::new(vec![
                PathCmd::move_to(Point::new(0.0, 0.0)),
                PathCmd::line_to(Point::new(2.0, 0.0)),
            ])],
        )
    }

    #[test]
    fn strokes_and_flashes_without_area_paint_nothing() {
        let (mut artwork, layer) = copper_artwork();
        for cap in [LineCap::Round, LineCap::Butt] {
            let stroke = open_stroke(&mut artwork, 0.0, cap);
            artwork.push_object(layer, stroke);
        }
        for diameter in [0.0, 1.0] {
            let aperture = artwork.push_aperture(Aperture::circle(diameter));
            artwork.push_object(layer, flash(Polarity::Dark, aperture, Affine2::IDENTITY));
        }
        let gerber = lower(&artwork);
        assert_eq!(gerber.apertures.len(), 1);
        assert!(matches!(
            gerber.objects.as_slice(),
            [WriterObject {
                kind: ObjectKind::Flash { .. },
                ..
            }]
        ));

        let (mut artwork, layer) = copper_artwork();
        let empty_round_rect = artwork.push_aperture(Aperture::solid(ApertureShape::RoundRect {
            width: 0.0,
            height: 1.0,
            radius: 0.1,
        }));
        artwork.push_object(
            layer,
            flash(Polarity::Dark, empty_round_rect, Affine2::IDENTITY),
        );

        let gerber =
            lower_artwork_layer(&artwork, GeometryAccuracy::new(0.0000001).unwrap()).unwrap();
        assert!(gerber.apertures.is_empty());
        assert!(gerber.objects.is_empty());
    }

    #[test]
    fn non_round_caps_image_as_their_outline() {
        for cap in [LineCap::Butt, LineCap::Square] {
            let (mut artwork, layer) = copper_artwork();
            let stroke = open_stroke(&mut artwork, 0.25, cap);
            artwork.push_object(layer, stroke);

            let (_, geometry) = reread(&lower(&artwork));
            let difference = image_difference(&artwork, &geometry);
            assert!(
                difference < 0.001,
                "{cap:?} cap differs by {difference} mm2"
            );
        }
    }

    #[test]
    fn single_flash_instances_expand_without_losing_placement_or_polarity() {
        let (mut artwork, layer) = copper_artwork();
        let aperture = artwork.push_aperture(Aperture::circle(1.0));
        let block = artwork.push_block();
        let mut anti_pad = flash(
            Polarity::Clear,
            aperture,
            Affine2::translation(Point::new(2.0, 3.0)),
        );
        anti_pad.meta.aperture_function = Some(vec!["AntiPad".to_string()]);
        artwork.push_block_object(block, anti_pad);
        artwork.push_object(
            layer,
            ArtworkObject::new(
                Polarity::Dark,
                ArtworkGeometry::Instance {
                    block,
                    transform: Affine2::translation(Point::new(10.0, 20.0)),
                },
            ),
        );

        let gerber = lower(&artwork);
        let [object] = gerber.objects.as_slice() else {
            panic!("expected one direct flash");
        };
        assert_eq!(object.polarity, Polarity::Clear);
        assert!(matches!(
            object.kind,
            ObjectKind::Flash {
                at: GerberPoint { x: 12.0, y: 23.0 },
                ..
            }
        ));
    }

    #[test]
    fn empty_blocks_and_zero_count_grids_emit_nothing() {
        let (mut artwork, layer) = copper_artwork();
        let empty = artwork.push_block();
        let transform = Affine2::translation(Point::new(10.0, 20.0));
        artwork.push_object(
            layer,
            ArtworkObject::new(
                Polarity::Dark,
                ArtworkGeometry::Instance {
                    block: empty,
                    transform,
                },
            ),
        );
        let block = artwork.push_block();
        let aperture = artwork.push_aperture(Aperture::circle(1.0));
        artwork.push_block_object(block, flash(Polarity::Dark, aperture, Affine2::IDENTITY));
        artwork.push_object(
            layer,
            ArtworkObject::new(
                Polarity::Dark,
                ArtworkGeometry::GridInstance {
                    block,
                    transform,
                    repeat: GridRepeat {
                        x_count: 0,
                        y_count: 3,
                        x_step: Point::new(5.0, 0.0),
                        y_step: Point::new(0.0, 5.0),
                    },
                },
            ),
        );

        let gerber = lower(&artwork);
        assert!(gerber.objects.is_empty());
        assert!(!reread(&gerber).0.contains("%ABD"));
    }

    #[test]
    fn compound_regions_lower_to_dark_single_contour_regions() {
        // One contour buffer with a material loop and a reverse-wound hole.
        let mut wound_hole = rect_payload(0.0, 0.0, 10.0, 10.0);
        wound_hole
            .cmds
            .extend(clockwise_rect_payload(2.0, 2.0, 8.0, 8.0).cmds);
        // A hole joined to its outer loop by a retraced bridge.
        let self_cut_donut = polygon_payload(
            [
                (0.0, 0.0),
                (4.0, 0.0),
                (4.0, 4.0),
                (0.0, 4.0),
                (0.0, 0.0),
                (1.0, 1.0),
                (3.0, 1.0),
                (3.0, 3.0),
                (1.0, 3.0),
                (1.0, 1.0),
                (0.0, 0.0),
            ]
            .map(|(x, y)| Point::new(x, y)),
        );
        let nested = [0.0, 1.0, 2.0, 3.0]
            .map(|inset| rect_payload(inset, inset, 10.0 - inset, 10.0 - inset))
            .to_vec();
        for (rule, contours, regions, area) in [
            (FillRule::EvenOdd, nested, Some(4), 56.0),
            (FillRule::NonZero, vec![wound_hole], Some(2), 64.0),
            (FillRule::EvenOdd, vec![self_cut_donut], None, 12.0),
        ] {
            let (mut artwork, layer) = copper_artwork();
            let mut pour = painted(&mut artwork, Polarity::Dark, Paint::Fill { rule }, contours);
            pour.meta.aperture_function = Some(vec!["Conductor".to_string()]);
            artwork.push_object(layer, pour);

            let gerber = lower(&artwork);
            assert!(!gerber.objects.is_empty());
            assert!(regions.is_none_or(|regions| gerber.objects.len() == regions));
            assert!(
                gerber
                    .objects
                    .iter()
                    .all(|object| object.polarity == Polarity::Dark
                        && is_single_contour_region(object)),
                "holes must lower to spec-compliant additive contours, not clears"
            );
            let (contents, _) = reread(&gerber);
            assert!(!contents.contains("%ABD"));
            assert!(!contents.contains("%AM"));
            assert!(contents.contains("%TA.AperFunction,Conductor*%"));
            let actual = parsed_area(&gerber);
            assert!((actual - area).abs() < 0.001, "{rule:?}: area was {actual}");
        }
    }

    #[test]
    fn pinched_even_odd_hole_snaps_to_simple_exact_contours() {
        for (offset, reflected) in [
            (0.0, false),
            (0.0, true),
            (0.0005, false),
            (-0.0005, false),
            (0.0005, true),
        ] {
            let map =
                |x: f64, y: f64| Point::new((if reflected { -x } else { x }) + offset, y + offset);
            let hole = [
                map(-2.0, -2.0),
                map(2.0, -2.0),
                map(0.0004, 0.0),
                map(2.0, 2.0),
                map(-2.0, 2.0),
                map(-0.0004, 0.0),
            ];
            let (rings, layer) = even_odd_region_layer(&[
                polygon_payload([
                    map(-5.0, -5.0),
                    map(5.0, -5.0),
                    map(5.0, 5.0),
                    map(-5.0, 5.0),
                ]),
                polygon_payload(hole),
            ]);
            // Two triangles of base 4 and height 2 when the neck collapses;
            // at a half-grid offset the neck remains one micrometre wide.
            let expected_area = if offset == 0.0 { 92.0 } else { 91.998 };
            let area: f64 = rings
                .iter()
                .map(|ring| region::ring_signed_area(ring).abs())
                .sum();
            assert!(
                (area - expected_area).abs() < 1e-12,
                "snap must preserve the analytic material area: {area} versus {expected_area}"
            );
            assert!((parsed_area(&layer) - expected_area).abs() < 1e-9);
        }
    }

    #[test]
    fn horizontal_cut_in_rounding_fixtures_emit_no_bridge_coordinates() {
        for source_y in [3.0004, 3.0006] {
            let (_, layer) = even_odd_region_layer(&[
                polygon_payload([
                    Point::new(0.0, 0.0),
                    Point::new(23.0, 0.0),
                    Point::new(23.0, 17.0),
                    Point::new(7.0, 17.0),
                ]),
                polygon_payload([
                    Point::new(9.0, source_y),
                    Point::new(15.0, 5.0),
                    Point::new(12.0, 9.0),
                ]),
            ]);
            let ObjectKind::Region { contours } = &layer.objects[0].kind else {
                unreachable!()
            };
            for contour in contours {
                let edges: Vec<_> = contour
                    .segments
                    .iter()
                    .map(|segment| match segment {
                        ContourSegment::Line { start, end } => (*start, *end),
                        _ => panic!("expected snapped lines"),
                    })
                    .collect();
                assert!(
                    !edges.iter().any(|&(a, b)| edges.contains(&(b, a))),
                    "decomposition must not insert a doubled bridge"
                );
            }
            parsed_area(&layer);
        }
    }

    #[test]
    fn collapsing_cut_in_fixtures_are_all_serializable() {
        for (top_y, dx) in [(3.001, 0.0), (3.003, 0.0), (3.001, -0.001), (3.003, -0.001)] {
            let (_, layer) = even_odd_region_layer(&[
                polygon_payload([
                    Point::new(dx, 0.0),
                    Point::new(10.0 + dx, 0.0),
                    Point::new(10.0 + dx, top_y),
                    Point::new(0.001 + dx, top_y),
                ]),
                polygon_payload([
                    Point::new(0.001 + dx, 3.0),
                    Point::new(2.0 + dx, 2.0),
                    Point::new(2.0 + dx, 3.0),
                ]),
            ]);
            parsed_area(&layer);
        }
    }

    #[test]
    fn compound_contour_aperture_is_additive_for_both_polarities() {
        for (polarity, expected) in [(Polarity::Dark, 400.0), (Polarity::Clear, 332.0)] {
            let (mut artwork, layer) = copper_artwork();
            let base = rect_payload(-10.0, -10.0, 10.0, 10.0);
            push_region(
                &mut artwork,
                layer,
                Polarity::Dark,
                FillRule::NonZero,
                vec![base],
            );
            let mut contour = rect_payload(-5.0, -5.0, 5.0, 5.0);
            for half in [3.0, 1.0] {
                contour
                    .cmds
                    .extend(rect_payload(-half, -half, half, half).cmds);
            }
            let aperture = contour_aperture(&mut artwork, contour, FillRule::EvenOdd);
            let transform = Affine2::placement(Point::new(2.0, 1.0), 90.0, Mirror::Y, 1.0);
            artwork.push_object(layer, flash(polarity, aperture, transform));

            let gerber = lower(&artwork);
            assert!(region_vertex_counts(&gerber).len() > 1);
            assert!((parsed_area(&gerber) - expected).abs() < 0.001);
        }
    }

    #[test]
    fn oversized_non_collinear_region_splits_contours() {
        let points: Vec<_> = (0..6001)
            .map(|i| {
                let angle = i as f64 * std::f64::consts::TAU / 6001.0;
                let radius = if i % 2 == 0 { 10.0 } else { 9.8 };
                Point::new(
                    (radius * angle.cos() * 1000.0).round() / 1000.0,
                    (radius * angle.sin() * 1000.0).round() / 1000.0,
                )
            })
            .collect();
        let outline = polygon_payload(points);
        let expected = ContourSet::from_contours(
            std::slice::from_ref(&outline),
            FillRule::EvenOdd,
            Resolution::default(),
        )
        .unwrap()
        .area();
        let (mut artwork, layer) = copper_artwork();
        let aperture = contour_aperture(&mut artwork, outline, FillRule::EvenOdd);
        artwork.push_object(layer, flash(Polarity::Dark, aperture, Affine2::IDENTITY));

        let gerber = lower(&artwork);
        let counts = region_vertex_counts(&gerber);
        assert!(counts.len() > 1);
        assert!(counts.iter().all(|vertices| *vertices <= 5000));
        assert!((parsed_area(&gerber) - expected).abs() < 0.01);
    }

    #[test]
    fn contour_apertures_image_their_fill_rule_whatever_the_winding() {
        // Two same-winding nested loops: NonZero fills solid, EvenOdd carves
        // the inner loop out.
        let mut nested = rect_payload(0.0, 0.0, 10.0, 10.0);
        nested.cmds.extend(rect_payload(2.0, 2.0, 8.0, 8.0).cmds);
        let translation = Affine2::translation(Point::new(20.0, 5.0));
        // Baking a mirrored basis reverses the outline's winding.
        let mirrored = Affine2 {
            m00: -1.0,
            m02: 30.0,
            ..translation
        };
        for (outline, fill_rule, transform, area, why) in [
            (
                nested,
                FillRule::EvenOdd,
                translation,
                64.0,
                "even-odd fill must carve the nested loop out",
            ),
            (
                clockwise_rect_payload(0.0, 0.0, 10.0, 10.0),
                FillRule::NonZero,
                translation,
                100.0,
                "a clockwise material loop must keep its full area",
            ),
            (
                rect_payload(0.0, 0.0, 10.0, 10.0),
                FillRule::NonZero,
                mirrored,
                100.0,
                "a mirrored basis must not invert the loop into a hole",
            ),
        ] {
            let (mut artwork, layer) = copper_artwork();
            let aperture = contour_aperture(&mut artwork, outline, fill_rule);
            artwork.push_object(layer, flash(Polarity::Dark, aperture, transform));
            let actual = parsed_area(&lower(&artwork));
            assert!((actual - area).abs() < 0.01, "{why}: {actual}");
        }
    }

    #[test]
    fn local_compound_region_holes_do_not_clear_prior_base_copper() {
        let (mut artwork, layer) = copper_artwork();
        for (rule, contours) in [
            (FillRule::NonZero, vec![rect_payload(0.0, 0.0, 10.0, 10.0)]),
            (
                FillRule::EvenOdd,
                vec![
                    rect_payload(2.0, 2.0, 8.0, 8.0),
                    rect_payload(4.0, 4.0, 6.0, 6.0),
                ],
            ),
        ] {
            let mut pour = painted(&mut artwork, Polarity::Dark, Paint::Fill { rule }, contours);
            pour.order.stage = PaintStage::Base;
            artwork.push_object(layer, pour);
        }

        let gerber = lower(&artwork);
        assert!(
            gerber
                .objects
                .iter()
                .all(|object| object.polarity == Polarity::Dark),
            "local holes must not lower to layer-global clear polarity"
        );
        let area = parsed_area(&gerber);
        assert!(
            (area - 100.0).abs() < 0.001,
            "donut hole cleared prior base copper; area was {area}"
        );
    }

    #[test]
    fn places_compound_regions_before_overlay_objects() {
        let (mut artwork, layer) = copper_artwork();
        // The trace comes first in source order; its stage places it last.
        let rule = FillRule::NonZero;
        let mut trace = painted(
            &mut artwork,
            Polarity::Dark,
            Paint::Fill { rule },
            vec![
                rect_payload(11.0, 0.0, 12.0, 1.0),
                rect_payload(11.0, 2.0, 12.0, 3.0),
            ],
        );
        trace.meta.net = Some("TRACE".to_string());
        artwork.push_object(layer, trace);
        let rule = FillRule::EvenOdd;
        let mut pour = painted(
            &mut artwork,
            Polarity::Dark,
            Paint::Fill { rule },
            vec![
                rect_payload(0.0, 0.0, 10.0, 10.0),
                rect_payload(2.0, 2.0, 8.0, 8.0),
            ],
        );
        pour.order.stage = PaintStage::Base;
        artwork.push_object(layer, pour);

        let gerber = lower(&artwork);
        let on_trace = |object: &WriterObject| {
            gerber.attribute_sets.get(object.attributes).unwrap()
                == [AttributeValue::new(".N", ["TRACE"])]
        };
        let first_trace = gerber.objects.iter().position(on_trace).unwrap();
        assert!(first_trace > 0);
        assert!(gerber.objects[first_trace..].iter().all(on_trace));
        assert!(
            gerber
                .objects
                .iter()
                .all(|object| object.polarity == Polarity::Dark && is_single_contour_region(object)),
            "positive local holes must not become clear-polarity objects"
        );
    }

    fn rect_payload(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> ContourBuf {
        polygon_payload([
            Point::new(min_x, min_y),
            Point::new(max_x, min_y),
            Point::new(max_x, max_y),
            Point::new(min_x, max_y),
        ])
    }

    fn clockwise_rect_payload(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> ContourBuf {
        polygon_payload([
            Point::new(min_x, min_y),
            Point::new(min_x, max_y),
            Point::new(max_x, max_y),
            Point::new(max_x, min_y),
        ])
    }

    fn circle_payload(center: Point, radius: f64) -> ContourBuf {
        ContourBuf::new(vec![
            PathCmd::move_to(Point::new(center.x + radius, center.y)),
            PathCmd::arc_to(Point::new(center.x - radius, center.y), center, false),
            PathCmd::arc_to(Point::new(center.x + radius, center.y), center, false),
            PathCmd::close(),
        ])
    }

    fn polygon_payload(points: impl IntoIterator<Item = Point>) -> ContourBuf {
        let mut bbox = BBox::empty();
        let mut cmds = Vec::new();
        for (index, point) in points.into_iter().enumerate() {
            bbox.include_point(point);
            cmds.push(if index == 0 {
                PathCmd::move_to(point)
            } else {
                PathCmd::line_to(point)
            });
        }
        cmds.push(PathCmd::close());
        ContourBuf::from_parts(bbox, cmds)
    }
}
