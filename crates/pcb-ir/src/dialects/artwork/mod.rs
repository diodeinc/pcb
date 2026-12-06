//! Source-independent ordered fabrication artwork.
//!
//! An object stream rather than flattened polygons: the interchange target
//! for source dialects such as IPC-2581 and Gerber while flashes, strokes,
//! regions, and ordered dark/clear paint still matter.

pub mod compare;
pub mod legalize;

use crate::geom::{AccuracyError, Resolution};
use std::collections::HashMap;
use std::hash::Hash;

use crate::dialects::{LayerRole, Side};
use crate::geom::path::ContourBuf;
use crate::geom::region::{self};
use crate::geom::{
    Affine2, BBox, Diagnostic, FillRule, Paint, PathArena, Point, Polarity, Span, shapes,
};

#[derive(Debug, Clone, Default)]
pub struct Document<LayerMeta = (), ObjectMeta = ()> {
    pub apertures: Vec<Aperture>,
    /// Reusable ordered sub-images. Blocks are target-independent; consumers
    /// either preserve or expand them explicitly.
    pub blocks: Vec<Block<ObjectMeta>>,
    pub layers: Vec<Layer<LayerMeta>>,
    pub objects: Vec<Object<ObjectMeta>>,
    pub arena: PathArena,
    pub diagnostics: Vec<Diagnostic>,
}

impl<LayerMeta, ObjectMeta> Document<LayerMeta, ObjectMeta> {
    pub fn new() -> Self {
        Self {
            apertures: Vec::new(),
            blocks: Vec::new(),
            layers: Vec::new(),
            objects: Vec::new(),
            arena: PathArena::default(),
            diagnostics: Vec::new(),
        }
    }

    pub fn push_layer(&mut self, mut layer: Layer<LayerMeta>) -> u32 {
        layer.objects = Span::new(self.objects.len() as u32, 0);
        let id = self.layers.len() as u32;
        self.layers.push(layer);
        id
    }

    pub fn push_block(&mut self) -> u32 {
        let id = self.blocks.len() as u32;
        self.blocks.push(Block {
            objects: Vec::new(),
            bbox: BBox::empty(),
        });
        id
    }

    pub fn push_block_object(&mut self, block_id: u32, object: Object<ObjectMeta>) -> u32 {
        let block = &mut self.blocks[block_id as usize];
        let id = block.objects.len() as u32;
        let bbox = object.bbox;
        block.objects.push(object);
        block.bbox = block.bbox.union(bbox);
        id
    }

    /// Register an aperture, reusing an existing identical definition.
    pub fn push_aperture(&mut self, aperture: Aperture) -> u32 {
        if let Some(existing) = self
            .apertures
            .iter()
            .position(|candidate| *candidate == aperture)
        {
            return existing as u32;
        }
        let id = self.apertures.len() as u32;
        self.apertures.push(aperture);
        id
    }

    /// Append an object to a layer, maintaining the layer's object span and
    /// bounding box. Objects for one layer must be pushed contiguously.
    pub fn push_object(&mut self, layer_id: u32, object: Object<ObjectMeta>) -> u32 {
        let id = self.objects.len() as u32;
        let bbox = object.bbox;
        self.objects.push(object);
        let layer = &mut self.layers[layer_id as usize];
        if layer.objects.is_empty() {
            layer.objects.start = id;
        }
        layer.objects.count += 1;
        layer.bbox = layer.bbox.union(bbox);
        id
    }

    /// Append a styled path; returns its index into `arena.paths`.
    pub fn push_path(
        &mut self,
        paint: Paint,
        contours: impl IntoIterator<Item = ContourBuf>,
    ) -> u32 {
        self.arena.push_path(paint, contours)
    }

    pub fn path_bbox(&self, path: u32) -> BBox {
        self.arena.path(path).bbox
    }

    pub fn warn(&mut self, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::warning(message));
    }

    pub fn validate(&self) -> Result<(), crate::geom::Diagnostics> {
        let mut diagnostics = crate::geom::Diagnostics::default();
        for (index, block) in self.blocks.iter().enumerate() {
            if let Err(message) = crate::geom::validate_bbox("artwork block", index, block.bbox) {
                diagnostics.error(message);
            }
            let object_name = format!("artwork block {index} object");
            for (object_index, object) in block.objects.iter().enumerate() {
                if let Some(error) = geometry_ref_error(self, object.geometry, index) {
                    diagnostics.error(format!("{object_name} {object_index} {error}"));
                }
                if let Err(message) =
                    crate::geom::validate_bbox(&object_name, object_index, object.bbox)
                {
                    diagnostics.error(message);
                }
            }
        }
        for (index, layer) in self.layers.iter().enumerate() {
            if let Err(message) =
                layer
                    .objects
                    .validate("artwork layer objects", index, self.objects.len())
            {
                diagnostics.error(message);
            }
            if let Err(message) = crate::geom::validate_bbox("artwork layer", index, layer.bbox) {
                diagnostics.error(message);
            }
        }
        for (index, object) in self.objects.iter().enumerate() {
            if let Some(error) = geometry_ref_error(self, object.geometry, self.blocks.len()) {
                diagnostics.error(format!("artwork object {index} {error}"));
            }
            if let Err(message) = crate::geom::validate_bbox("artwork object", index, object.bbox) {
                diagnostics.error(message);
            }
        }
        for (index, aperture) in self.apertures.iter().enumerate() {
            if !aperture.hole_fits() {
                diagnostics.error(format!(
                    "artwork aperture {index} has a hole reaching outside its shape"
                ));
            }
        }
        self.arena.validate_into("artwork", &mut diagnostics);
        diagnostics.into_result()
    }
}

fn geometry_ref_error<LayerMeta, ObjectMeta>(
    doc: &Document<LayerMeta, ObjectMeta>,
    geometry: Geometry,
    block_limit: usize,
) -> Option<String> {
    match geometry {
        Geometry::Flash { aperture, .. } if aperture as usize >= doc.apertures.len() => {
            Some(format!("references missing aperture {aperture}"))
        }
        Geometry::Stroke { path } | Geometry::Region { path }
            if path as usize >= doc.arena.paths.len() =>
        {
            Some(format!("references missing path {path}"))
        }
        Geometry::Stroke { path } if doc.arena.path(path).paint.stroke().is_none() => {
            Some(format!("strokes path {path}, which is not stroke-painted"))
        }
        Geometry::Region { path } if !doc.arena.path(path).is_filled() => {
            Some(format!("fills path {path}, which is not fill-painted"))
        }
        Geometry::Instance { block, .. } | Geometry::GridInstance { block, .. }
            if block as usize >= doc.blocks.len() =>
        {
            Some(format!("references missing block {block}"))
        }
        Geometry::Instance { block, .. } | Geometry::GridInstance { block, .. }
            if block as usize >= block_limit =>
        {
            Some(format!(
                "references block {block}; reusable blocks must reference earlier blocks"
            ))
        }
        _ => None,
    }
}

/// A reusable ordered sub-image in local coordinates.
#[derive(Debug, Clone)]
pub struct Block<Meta = ()> {
    /// Blocks are topologically ordered: instances may only reference an
    /// earlier block. This makes cycles unrepresentable in valid artwork.
    pub objects: Vec<Object<Meta>>,
    pub bbox: BBox,
}

#[derive(Debug, Clone)]
pub struct Layer<Meta = ()> {
    pub name: String,
    pub role: LayerRole,
    pub side: Side,
    pub objects: Span,
    pub bbox: BBox,
    pub meta: Meta,
}

impl<Meta: Default> Layer<Meta> {
    pub fn new(name: impl Into<String>, role: LayerRole, side: Side) -> Self {
        Self {
            name: name.into(),
            role,
            side,
            objects: Span::EMPTY,
            bbox: BBox::empty(),
            meta: Meta::default(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Object<Meta = ()> {
    pub polarity: Polarity,
    pub order: PaintOrder,
    pub geometry: Geometry,
    pub bbox: BBox,
    pub meta: Meta,
}

impl<Meta: Default> Object<Meta> {
    pub fn new(polarity: Polarity, geometry: Geometry) -> Self {
        Self {
            polarity,
            order: PaintOrder::default(),
            geometry,
            bbox: BBox::empty(),
            meta: Meta::default(),
        }
    }
}

/// Where an object stands in its layer's paint.
///
/// Paint is sequential: a clear removes whatever was painted before it, in
/// source order, whatever the stages involved. `Base` and `Overlay` only
/// say what kind of material an object is, for targets that group their
/// output by it; `FinalCutout` alone changes the image, by painting after
/// everything else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum PaintStage {
    /// Base images such as pours.
    Base,
    /// Pads, vias, traces, fiducials.
    #[default]
    Overlay,
    /// Deliberate final removals applied after all material has been painted.
    FinalCutout,
}

impl PaintStage {
    /// The stage a block's child paints in under an instance staged `self`.
    ///
    /// A layer stages only its own objects, so an instance's stage is its
    /// whole block's: every child of a final cutout cuts last, and a child
    /// staged a final cutout under any other instance paints in place.
    pub fn of_child(self, child: Self) -> Self {
        match (self, child) {
            (Self::FinalCutout, _) => Self::FinalCutout,
            (outer, Self::FinalCutout) => outer,
            (_, child) => child,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaintOrder {
    pub stage: PaintStage,
}

/// A regular two-axis repetition of one reusable artwork block.
///
/// Step vectors are expressed in the instance's parent coordinate system.
/// Keeping them as vectors allows outer panel placements to rotate the grid
/// without expanding its members.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridRepeat {
    pub x_count: u32,
    pub y_count: u32,
    pub x_step: Point,
    pub y_step: Point,
}

impl GridRepeat {
    /// Translation of occurrence `(ix, iy)` relative to the grid's base
    /// placement.
    pub fn offset(self, ix: u32, iy: u32) -> Point {
        Point::new(
            ix as f64 * self.x_step.x + iy as f64 * self.y_step.x,
            ix as f64 * self.x_step.y + iy as f64 * self.y_step.y,
        )
    }

    /// Translations of every occurrence, x-fastest.
    pub fn offsets(self) -> impl Iterator<Item = Point> {
        (0..self.y_count).flat_map(move |iy| (0..self.x_count).map(move |ix| self.offset(ix, iy)))
    }

    /// Bounds of one occurrence's `base` bounds repeated across the grid.
    pub fn bbox(self, base: BBox) -> BBox {
        if self.x_count == 0 || self.y_count == 0 {
            return BBox::empty();
        }
        let x = self.x_count.saturating_sub(1);
        let y = self.y_count.saturating_sub(1);
        [(0, 0), (x, 0), (0, y), (x, y)]
            .into_iter()
            .map(|(ix, iy)| self.offset(ix, iy))
            .fold(BBox::empty(), |bbox, offset| {
                bbox.union(BBox::new(base.min + offset, base.max + offset))
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Geometry {
    /// A standard aperture stamped under a placement transform.
    Flash { aperture: u32, transform: Affine2 },
    /// A stroked centerline path (`arena.paths` index, stroke paint).
    Stroke { path: u32 },
    /// A filled region path (`arena.paths` index, fill paint).
    Region { path: u32 },
    /// A reusable ordered sub-image placed under an affine transform.
    Instance { block: u32, transform: Affine2 },
    /// A reusable ordered sub-image placed on a regular grid.
    GridInstance {
        block: u32,
        transform: Affine2,
        repeat: GridRepeat,
    },
}

/// A standard aperture: a primitive shape with an optional round hole.
#[derive(Debug, Clone, PartialEq)]
pub struct Aperture {
    pub shape: ApertureShape,
    /// Diameter of the round hole through the aperture; `0.0` means solid.
    /// The hole lies inside the shape ([`Aperture::hole_fits`]): the image is
    /// the shape less the hole, which even-odd fill gives only then.
    pub hole_diameter: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ApertureShape {
    Circle {
        diameter: f64,
    },
    Rectangle {
        width: f64,
        height: f64,
    },
    Obround {
        width: f64,
        height: f64,
    },
    /// Regular polygon inscribed in `diameter`, first vertex at
    /// `rotation_degrees` from the positive X axis.
    Polygon {
        diameter: f64,
        vertices: u32,
        rotation_degrees: f64,
    },
    /// Rectangle with all four corners rounded to `radius`. A radius above
    /// `min(width, height) / 2` images clamped to that limit.
    RoundRect {
        width: f64,
        height: f64,
        radius: f64,
    },
    /// An arbitrary origin-local filled contour, shared by every flash of
    /// this aperture, painted under its source path's fill rule. This is
    /// how repeated dictionary instances stay instances all the way to the
    /// output.
    Contour {
        outline: ContourBuf,
        fill_rule: FillRule,
    },
}

impl Aperture {
    pub fn solid(shape: ApertureShape) -> Self {
        Self {
            shape,
            hole_diameter: 0.0,
        }
    }

    pub fn circle(diameter: f64) -> Self {
        Self::solid(ApertureShape::Circle { diameter })
    }

    /// Flatten to local-space contours. With a hole, the result is the outer
    /// shape plus the hole contour and must be filled with `EvenOdd`.
    pub fn contours(&self) -> Vec<ContourBuf> {
        let outer = match &self.shape {
            ApertureShape::Circle { diameter } => shapes::circle(*diameter),
            ApertureShape::Rectangle { width, height } => shapes::rect(*width, *height),
            ApertureShape::Obround { width, height } => shapes::obround(*width, *height),
            ApertureShape::Polygon {
                diameter,
                vertices,
                rotation_degrees,
            } => shapes::regular_polygon(*diameter, *vertices, *rotation_degrees),
            ApertureShape::RoundRect {
                width,
                height,
                radius,
            } => shapes::rounded_rect(*width, *height, *radius, shapes::ALL_CORNERS),
            ApertureShape::Contour { outline, .. } => return vec![outline.clone()],
        };
        let mut contours: Vec<ContourBuf> = outer.into_iter().collect();
        if !contours.is_empty() && self.hole_diameter > 0.0 {
            contours.extend(shapes::circle(self.hole_diameter));
        }
        contours
    }

    /// Whether the hole lies inside the shape, so that filling the two
    /// even-odd images the shape less the hole. A hole reaching outside
    /// would paint its overhang, so such an image is not an aperture with a
    /// hole; its source composes it into a contour instead.
    pub fn hole_fits(&self) -> bool {
        let inscribed = match &self.shape {
            ApertureShape::Circle { diameter } => *diameter,
            ApertureShape::Rectangle { width, height }
            | ApertureShape::Obround { width, height }
            | ApertureShape::RoundRect { width, height, .. } => width.min(*height),
            ApertureShape::Polygon {
                diameter, vertices, ..
            } => diameter * (std::f64::consts::PI / f64::from(*vertices)).cos(),
            ApertureShape::Contour { .. } => return self.hole_diameter <= 0.0,
        };
        self.hole_diameter <= inscribed
    }

    pub fn fill_rule(&self) -> FillRule {
        match &self.shape {
            ApertureShape::Contour { fill_rule, .. } => *fill_rule,
            _ if self.hole_diameter > 0.0 => FillRule::EvenOdd,
            _ => FillRule::NonZero,
        }
    }

    pub fn bbox(&self) -> BBox {
        match &self.shape {
            ApertureShape::Circle { diameter } | ApertureShape::Polygon { diameter, .. } => {
                BBox::from_point(Point::ZERO).expand(diameter / 2.0)
            }
            ApertureShape::Rectangle { width, height }
            | ApertureShape::Obround { width, height }
            | ApertureShape::RoundRect { width, height, .. } => BBox::new(
                Point::new(-width / 2.0, -height / 2.0),
                Point::new(width / 2.0, height / 2.0),
            ),
            ApertureShape::Contour { outline, .. } => outline.bbox,
        }
    }
}

/// Recompute object and layer bounds bottom-up (after arena mutation).
pub fn normalize_bounds<LayerMeta, ObjectMeta>(doc: &mut Document<LayerMeta, ObjectMeta>) {
    doc.arena.recompute_bounds();
    for block_index in 0..doc.blocks.len() {
        let bboxes = doc.blocks[block_index]
            .objects
            .iter()
            .map(|object| geometry_bbox(doc, object.geometry))
            .collect::<Vec<_>>();
        for (object, bbox) in doc.blocks[block_index].objects.iter_mut().zip(bboxes) {
            object.bbox = bbox;
        }
        doc.blocks[block_index].bbox = doc.blocks[block_index]
            .objects
            .iter()
            .fold(BBox::empty(), |bbox, object| bbox.union(object.bbox));
    }
    for object_index in 0..doc.objects.len() {
        doc.objects[object_index].bbox = geometry_bbox(doc, doc.objects[object_index].geometry);
    }
    for layer in &mut doc.layers {
        layer.bbox = layer
            .objects
            .slice(&doc.objects)
            .iter()
            .fold(BBox::empty(), |bbox, object| bbox.union(object.bbox));
    }
}

/// A layer's objects in paint order, each with the polarity it images with.
///
/// Objects paint in source order, then the final cutouts. A final cutout
/// removes material wherever the layer has any, and on every copper layer;
/// on a layer of nothing but cutouts, such as a drill or rout document, the
/// cutouts are the image and keep their own polarity.
pub fn paint_ordered<'a, LayerMeta, ObjectMeta>(
    layer: &Layer<LayerMeta>,
    objects: &'a [Object<ObjectMeta>],
) -> Vec<(Polarity, &'a Object<ObjectMeta>)> {
    let (cutouts, painted): (Vec<_>, Vec<_>) = objects
        .iter()
        .partition(|object| object.order.stage == PaintStage::FinalCutout);
    let removes = !painted.is_empty() || layer.role == LayerRole::Copper;
    painted
        .into_iter()
        .map(|object| (object.polarity, object))
        .chain(cutouts.into_iter().map(|object| {
            let polarity = if removes {
                Polarity::Clear
            } else {
                object.polarity
            };
            (polarity, object)
        }))
        .collect()
}

/// One layer's owner images in first-paint order; every image is a
/// regularized ring set.
pub type OwnerImages<Owner> = Vec<(Owner, region::ContourSet)>;

pub type OwnerRegionLayers<Owner> = Vec<OwnerImages<Owner>>;

/// A flash or path as one placement images it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Primitive {
    Flash(u32),
    Path(u32),
}

/// One primitive of a layer's paint, with every enclosing block instance
/// resolved into its polarity and placement.
pub(crate) struct Placed<'a, ObjectMeta> {
    pub(crate) polarity: Polarity,
    pub(crate) primitive: Primitive,
    pub(crate) transform: Affine2,
    /// Whether another placement can image the same primitive: apertures and
    /// block content are shared, a layer's own paths are not.
    shared: bool,
    meta: &'a ObjectMeta,
}

/// A layer's paint as the sequence of primitives that images it: what the
/// region fold composes and what a raster paints, in the same order.
pub(crate) fn placed_layer<'a, LayerMeta, ObjectMeta>(
    doc: &'a Document<LayerMeta, ObjectMeta>,
    layer: &Layer<LayerMeta>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Vec<Placed<'a, ObjectMeta>> {
    let mut placed = Vec::new();
    for (polarity, object) in paint_ordered(layer, layer.objects.slice(&doc.objects)) {
        // A final cutout images clear whatever its own polarity says.
        let context = polarity.compose(object.polarity);
        place_primitives(
            doc,
            object,
            (context, Affine2::IDENTITY, doc.blocks.len()),
            &mut placed,
            diagnostics,
        );
    }
    placed
}

fn place_primitives<'a, LayerMeta, ObjectMeta>(
    doc: &'a Document<LayerMeta, ObjectMeta>,
    object: &'a Object<ObjectMeta>,
    (polarity, transform, block_limit): (Polarity, Affine2, usize),
    out: &mut Vec<Placed<'a, ObjectMeta>>,
    diagnostics: &mut Vec<Diagnostic>,
) {
    let polarity = polarity.compose(object.polarity);
    let shared = block_limit < doc.blocks.len();
    let (block, placements): (u32, Vec<Affine2>) = match object.geometry {
        Geometry::Flash {
            aperture,
            transform: placement,
        } => {
            if aperture as usize >= doc.apertures.len() {
                diagnostics.push(Diagnostic::warning(
                    "Skipping artwork flash with invalid aperture reference",
                ));
                return;
            }
            out.push(Placed {
                polarity,
                primitive: Primitive::Flash(aperture),
                transform: transform.concat(placement),
                shared: true,
                meta: &object.meta,
            });
            return;
        }
        Geometry::Stroke { path } | Geometry::Region { path } => {
            if path as usize >= doc.arena.paths.len() {
                diagnostics.push(Diagnostic::warning(
                    "Skipping artwork path with invalid path reference",
                ));
                return;
            }
            out.push(Placed {
                polarity,
                primitive: Primitive::Path(path),
                transform,
                shared,
                meta: &object.meta,
            });
            return;
        }
        Geometry::Instance {
            block,
            transform: placement,
        } => (block, vec![placement]),
        Geometry::GridInstance {
            block,
            transform: placement,
            repeat,
        } => (
            block,
            repeat
                .offsets()
                .map(|offset| Affine2::translation(offset).concat(placement))
                .collect(),
        ),
    };
    // Blocks reference only earlier blocks, so a walk always terminates.
    if block as usize >= block_limit {
        diagnostics.push(Diagnostic::warning(format!(
            "Skipping artwork instance of missing or non-earlier block {block}"
        )));
        return;
    }
    for placement in placements {
        for child in &doc.blocks[block as usize].objects {
            place_primitives(
                doc,
                child,
                (polarity, transform.concat(placement), block as usize),
                out,
                diagnostics,
            );
        }
    }
}

fn prepare(
    apertures: &[Aperture],
    arena: &PathArena,
    primitive: Primitive,
    transform: Affine2,
    resolution: Resolution,
) -> Result<region::ContourSet, AccuracyError> {
    match primitive {
        Primitive::Flash(aperture) => {
            let aperture = &apertures[aperture as usize];
            let contours = aperture
                .contours()
                .into_iter()
                .map(|contour| contour.transformed(transform))
                .collect::<Vec<_>>();
            region::ContourSet::from_contours(&contours, aperture.fill_rule(), resolution)
        }
        // Strokes outline in the path's own frame, so a placement that is
        // not a similarity images the stroke it actually transforms.
        Primitive::Path(path) => region::ContourSet::from_placed_painted_paths(
            arena,
            [(arena.path(path), transform)],
            resolution,
        ),
    }
}

/// Compose owner regions from retained source curves at one resolution.
///
/// Dark objects add material to the owner the caller names for them; owners
/// the caller declines are skipped, since they cannot change another owner's
/// image. Clear objects and final cutouts subtract from every owner painted
/// before them. This is where artwork is prepared: the returned regions
/// carry the cost of strokes, flattening and paint folds, and every region
/// derived from them inherits the budget.
pub fn compose_owner_regions<LayerMeta, ObjectMeta, Owner: Clone + Eq + Hash + Send>(
    doc: &Document<LayerMeta, ObjectMeta>,
    owner: impl Fn(&ObjectMeta) -> Option<Owner>,
    resolution: Resolution,
) -> Result<(OwnerRegionLayers<Owner>, Vec<Diagnostic>), AccuracyError> {
    compose_owner_regions_with(doc, owner, resolution, true)
}

/// Like [`compose_owner_regions`], but returns empty placeholder regions for
/// non-cleared owners whose image is non-empty, avoiding per-instance
/// translation and `PaintComposer` overhead when callers only need presence.
pub fn compose_owner_presence<LayerMeta, ObjectMeta, Owner: Clone + Eq + Hash + Send>(
    doc: &Document<LayerMeta, ObjectMeta>,
    owner: impl Fn(&ObjectMeta) -> Option<Owner>,
    resolution: Resolution,
) -> Result<(OwnerRegionLayers<Owner>, Vec<Diagnostic>), AccuracyError> {
    compose_owner_regions_with(doc, owner, resolution, false)
}

fn shared_key(primitive: Primitive, tf: Affine2) -> (Primitive, [u64; 4]) {
    (
        primitive,
        [tf.m00, tf.m01, tf.m10, tf.m11].map(f64::to_bits),
    )
}

fn compose_owner_regions_with<LayerMeta, ObjectMeta, Owner: Clone + Eq + Hash + Send>(
    doc: &Document<LayerMeta, ObjectMeta>,
    owner: impl Fn(&ObjectMeta) -> Option<Owner>,
    resolution: Resolution,
    need_images: bool,
) -> Result<(OwnerRegionLayers<Owner>, Vec<Diagnostic>), AccuracyError> {
    use rayon::prelude::*;
    let mut diagnostics = doc.diagnostics.clone();
    let strict_resolution = resolution.strict();
    let mut prepared_shared: HashMap<(Primitive, [u64; 4]), region::ContourSet> = HashMap::new();
    let mut layers = Vec::with_capacity(doc.layers.len());
    for layer in &doc.layers {
        let placed = placed_layer(doc, layer, &mut diagnostics);
        let item_bbox = |item: &Placed<'_, ObjectMeta>| match item.primitive {
            Primitive::Flash(ap) => doc.apertures[ap as usize]
                .bbox()
                .transformed(item.transform),
            Primitive::Path(p) => doc.arena.path(p).bbox.transformed(item.transform),
        };
        let mut owner_indices: HashMap<Owner, usize> = HashMap::new();
        let mut states: Vec<(Owner, region::PaintComposer, BBox)> = Vec::new();
        let (mut dark_bboxes, mut dark_meta, mut raw_items) = (Vec::new(), Vec::new(), Vec::new());
        for (idx, item) in placed.iter().enumerate() {
            match item.polarity {
                Polarity::Dark => {
                    let Some(o) = owner(item.meta) else {
                        continue;
                    };
                    let bb = item_bbox(item);
                    let oi = *owner_indices.entry(o.clone()).or_insert_with(|| {
                        states.push((o, region::PaintComposer::new(resolution), BBox::empty()));
                        states.len() - 1
                    });
                    dark_bboxes.push(bb);
                    dark_meta.push((idx, oi));
                    raw_items.push((Some(oi), idx, bb));
                }
                Polarity::Clear if !dark_bboxes.is_empty() => {
                    raw_items.push((None, idx, item_bbox(item)));
                }
                Polarity::Clear => {}
            }
        }
        let dark_index = (!dark_bboxes.is_empty() && raw_items.iter().any(|(o, _, _)| o.is_none()))
            .then(|| crate::geom::dfm::BBoxIndex::new(dark_bboxes));

        enum ActiveOp {
            Dark(usize),
            Clear(Vec<usize>),
        }
        let mut active = Vec::with_capacity(raw_items.len());
        let (mut new_shared, mut seen_shared, mut unshared) =
            (Vec::new(), std::collections::HashSet::new(), Vec::new());
        let mut owner_cleared = vec![false; states.len()];
        for (selected, idx, bb) in raw_items {
            let op = match selected {
                Some(oi) => ActiveOp::Dark(oi),
                None => {
                    let mut targets: Vec<usize> = dark_index
                        .as_ref()
                        .unwrap()
                        .query(bb)
                        .into_iter()
                        .filter_map(|di| (dark_meta[di].0 < idx).then_some(dark_meta[di].1))
                        .collect();
                    if targets.is_empty() {
                        continue;
                    }
                    targets.sort_unstable();
                    targets.dedup();
                    for &oi in &targets {
                        owner_cleared[oi] = true;
                    }
                    ActiveOp::Clear(targets)
                }
            };
            let item = &placed[idx];
            if item.shared {
                let key = shared_key(item.primitive, item.transform);
                if !prepared_shared.contains_key(&key) && seen_shared.insert(key) {
                    new_shared.push((
                        key,
                        Affine2 {
                            m02: 0.0,
                            m12: 0.0,
                            ..item.transform
                        },
                    ));
                }
            } else {
                unshared.push((active.len(), item.primitive, item.transform));
            }
            active.push((op, idx));
        }

        let (apertures, arena) = (&doc.apertures, &doc.arena);
        let built_shared: Vec<_> = new_shared
            .into_par_iter()
            .map(|(k, orient)| {
                Ok((
                    k,
                    prepare(apertures, arena, k.0, orient, strict_resolution)?,
                ))
            })
            .collect::<Result<_, AccuracyError>>()?;
        let built_unshared: Vec<_> = unshared
            .into_par_iter()
            .map(|(pos, prim, tf)| {
                Ok((pos, prepare(apertures, arena, prim, tf, strict_resolution)?))
            })
            .collect::<Result<_, AccuracyError>>()?;
        prepared_shared.extend(built_shared);
        let mut unshared_map: Vec<Option<region::ContourSet>> =
            (0..active.len()).map(|_| None).collect();
        for (pos, cs) in built_unshared {
            unshared_map[pos] = Some(cs);
        }

        let mut owner_present = vec![false; states.len()];
        for (pos, (op, idx)) in active.into_iter().enumerate() {
            let item = &placed[idx];
            if !need_images
                && let ActiveOp::Dark(index) = op
                && !owner_cleared[index]
            {
                let non_empty = if item.shared {
                    !prepared_shared[&shared_key(item.primitive, item.transform)].is_empty()
                } else {
                    !unshared_map[pos].take().unwrap().is_empty()
                };
                owner_present[index] |= non_empty;
                continue;
            }
            let image = if item.shared {
                let key = shared_key(item.primitive, item.transform);
                prepared_shared[&key]
                    .translated(Point::new(item.transform.m02, item.transform.m12))?
            } else {
                unshared_map[pos].take().unwrap()
            };
            if image.is_empty() {
                continue;
            }
            match op {
                ActiveOp::Dark(index) => {
                    let (_, composer, bbox) = &mut states[index];
                    *bbox = bbox.union(image.bbox);
                    composer.push(Polarity::Dark, image);
                }
                ActiveOp::Clear(targets) => {
                    let hits: Vec<usize> = targets
                        .into_iter()
                        .filter(|&i| states[i].2.intersects(image.bbox))
                        .collect();
                    if let Some((&last, rest)) = hits.split_last() {
                        for &i in rest {
                            states[i].1.push(Polarity::Clear, image.clone());
                        }
                        states[last].1.push(Polarity::Clear, image);
                    }
                }
            }
        }

        let owners: Vec<_> = states
            .into_par_iter()
            .enumerate()
            .map(|(index, (owner, composer, _))| {
                if !need_images && !owner_cleared[index] {
                    return Ok(owner_present[index]
                        .then(|| (owner, region::ContourSet::empty(resolution))));
                }
                let image = composer.finish()?;
                Ok((!image.is_empty()).then_some((owner, image)))
            })
            .collect::<Result<Vec<_>, AccuracyError>>()?
            .into_iter()
            .flatten()
            .collect();
        layers.push(owners);
    }
    Ok((layers, diagnostics))
}

/// The composed image of the document's first layer, whatever owns it.
pub fn compose_layer_image<LayerMeta, ObjectMeta>(
    doc: &Document<LayerMeta, ObjectMeta>,
    resolution: Resolution,
) -> Result<region::ContourSet, AccuracyError> {
    let (layers, _) = compose_owner_regions(doc, |_| Some(()), resolution)?;
    let image = layers
        .into_iter()
        .next()
        .and_then(|mut owners| owners.pop());
    Ok(image.map_or_else(|| region::ContourSet::empty(resolution), |(_, image)| image))
}

fn geometry_bbox<LayerMeta, ObjectMeta>(
    doc: &Document<LayerMeta, ObjectMeta>,
    geometry: Geometry,
) -> BBox {
    let block_bbox = |block: u32, transform| {
        let block = doc.blocks.get(block as usize)?;
        Some(block.bbox.transformed(transform))
    };
    let bbox = match geometry {
        Geometry::Region { path } | Geometry::Stroke { path } => {
            doc.arena.paths.get(path as usize).map(|path| path.bbox)
        }
        Geometry::Flash {
            aperture,
            transform,
        } => doc
            .apertures
            .get(aperture as usize)
            .map(|aperture| aperture.bbox().transformed(transform)),
        Geometry::Instance { block, transform } => block_bbox(block, transform),
        Geometry::GridInstance {
            block,
            transform,
            repeat,
        } => block_bbox(block, transform).map(|bbox| repeat.bbox(bbox)),
    };
    bbox.unwrap_or_else(BBox::empty)
}

/// Materialize all reusable block instances into ordinary layer objects.
///
/// This is the explicit fallback for consumers that cannot preserve
/// hierarchy. Paths are transformed exactly once at each final placement;
/// aperture flashes retain composed affine transforms.
pub fn expand_instances<LayerMeta: Clone, ObjectMeta: Clone>(
    doc: &Document<LayerMeta, ObjectMeta>,
) -> Document<LayerMeta, ObjectMeta> {
    expand_instances_with_grid_policy(doc, false)
}

/// Materialize ordinary hierarchy while preserving explicit regular grids.
///
/// The result contains no ordinary instances anywhere: nested grids
/// materialize until each retained grid references a primitive-only block,
/// with outer transforms composed into its base placement, step vectors,
/// and block contents.
pub fn expand_instances_preserving_grids<LayerMeta: Clone, ObjectMeta: Clone>(
    doc: &Document<LayerMeta, ObjectMeta>,
) -> Document<LayerMeta, ObjectMeta> {
    expand_instances_with_grid_policy(doc, true)
}

fn expand_instances_with_grid_policy<LayerMeta: Clone, ObjectMeta: Clone>(
    doc: &Document<LayerMeta, ObjectMeta>,
    preserve_grids: bool,
) -> Document<LayerMeta, ObjectMeta> {
    let mut out = Document::new();
    out.apertures = doc.apertures.clone();
    out.arena = doc.arena.clone();
    out.diagnostics = doc.diagnostics.clone();
    let mut block_contains_grid = Vec::with_capacity(doc.blocks.len());
    for block in &doc.blocks {
        block_contains_grid.push(block.objects.iter().any(|object| {
            match object.geometry {
                Geometry::GridInstance { .. } => true,
                Geometry::Instance { block, .. } => block_contains_grid
                    .get(block as usize)
                    .copied()
                    .unwrap_or(false),
                _ => false,
            }
        }));
    }
    if preserve_grids {
        flatten_leaf_blocks(doc, &mut out, &block_contains_grid);
    }

    for layer in &doc.layers {
        out.push_layer(Layer {
            name: layer.name.clone(),
            role: layer.role,
            side: layer.side,
            objects: Span::EMPTY,
            bbox: BBox::empty(),
            meta: layer.meta.clone(),
        });
    }

    for (layer_index, layer) in doc.layers.iter().enumerate() {
        for object in layer.objects.slice(&doc.objects) {
            expand_object_into_layer(
                doc,
                &mut out,
                layer_index as u32,
                object,
                InstanceExpansion {
                    transform: Affine2::IDENTITY,
                    polarity: Polarity::Dark,
                    stage: None,
                    preserve_grids,
                    block_contains_grid: &block_contains_grid,
                },
                doc.blocks.len(),
            );
        }
    }
    normalize_bounds(&mut out);
    out
}

/// Rebuild every grid-free block as primitive-only geometry so retained
/// grids never require a hierarchy walk in consumers. Blocks containing
/// grids are copied verbatim; expansion never retains a grid of them.
fn flatten_leaf_blocks<LayerMeta, ObjectMeta: Clone>(
    doc: &Document<LayerMeta, ObjectMeta>,
    out: &mut Document<LayerMeta, ObjectMeta>,
    block_contains_grid: &[bool],
) {
    for (index, block) in doc.blocks.iter().enumerate() {
        let id = out.push_block();
        for object in &block.objects {
            match object.geometry {
                Geometry::Instance {
                    block: child,
                    transform,
                } if !block_contains_grid[index] => {
                    if child as usize >= index {
                        out.warn(format!(
                            "Skipping artwork instance of non-earlier block {child}"
                        ));
                        continue;
                    }
                    let children = out.blocks[child as usize].objects.clone();
                    for child_object in children {
                        let geometry = transformed_geometry(out, child_object.geometry, transform);
                        out.push_block_object(
                            id,
                            Object {
                                polarity: object.polarity.compose(child_object.polarity),
                                order: PaintOrder {
                                    stage: object.order.stage.of_child(child_object.order.stage),
                                },
                                geometry,
                                bbox: BBox::empty(),
                                meta: child_object.meta,
                            },
                        );
                    }
                }
                _ => {
                    out.push_block_object(id, object.clone());
                }
            }
        }
    }
}

/// The closed outlines a layer's dark draws and regions trace, joined end
/// to end within `tolerance`: a profile layer's board edges, however the
/// outline was broken into draws. Widths are ignored; the centreline is the
/// edge.
pub fn closed_outlines<LayerMeta: Clone, ObjectMeta: Clone>(
    doc: &Document<LayerMeta, ObjectMeta>,
    layer: u32,
    tolerance: f64,
) -> Vec<ContourBuf> {
    let flat = expand_instances(doc);
    let objects = flat.layers[layer as usize].objects.slice(&flat.objects);
    let runs = objects
        .iter()
        .filter(|object| object.polarity == Polarity::Dark)
        .filter_map(|object| match object.geometry {
            Geometry::Stroke { path } | Geometry::Region { path } => Some(path),
            _ => None,
        })
        .flat_map(|path| flat.arena.contour_bufs(flat.arena.path(path).contours));
    crate::geom::path::join_closed_contours(runs, tolerance)
}

/// Copy `source`'s apertures, paths and blocks into `target`'s tables and
/// return each source layer's objects as they image there, their metadata
/// mapped by `meta`. The objects are not placed on any layer: the caller
/// draws them where it wants them, as it would objects lowered straight
/// into `target`.
pub fn import_layer_objects<SourceLayer, SourceObject, TargetLayer, TargetObject>(
    target: &mut Document<TargetLayer, TargetObject>,
    source: &Document<SourceLayer, SourceObject>,
    meta: impl Fn(&SourceObject) -> TargetObject,
) -> Vec<Vec<Object<TargetObject>>> {
    let apertures = source
        .apertures
        .iter()
        .map(|aperture| target.push_aperture(aperture.clone()))
        .collect::<Vec<_>>();
    let paths = source
        .arena
        .paths
        .iter()
        .map(|path| {
            let contours = source.arena.contour_bufs(path.contours);
            target.push_path(path.paint, contours)
        })
        .collect::<Vec<_>>();
    let first_block = target.blocks.len() as u32;
    let geometry = |geometry: Geometry| match geometry {
        Geometry::Flash {
            aperture,
            transform,
        } => Geometry::Flash {
            aperture: apertures[aperture as usize],
            transform,
        },
        Geometry::Stroke { path } => Geometry::Stroke {
            path: paths[path as usize],
        },
        Geometry::Region { path } => Geometry::Region {
            path: paths[path as usize],
        },
        Geometry::Instance { block, transform } => Geometry::Instance {
            block: first_block + block,
            transform,
        },
        Geometry::GridInstance {
            block,
            transform,
            repeat,
        } => Geometry::GridInstance {
            block: first_block + block,
            transform,
            repeat,
        },
    };
    let object = |object: &Object<SourceObject>| Object {
        polarity: object.polarity,
        order: object.order,
        geometry: geometry(object.geometry),
        bbox: object.bbox,
        meta: meta(&object.meta),
    };
    // Blocks keep their order, so each still references only earlier ones.
    for block in &source.blocks {
        let id = target.push_block();
        for source_object in &block.objects {
            target.push_block_object(id, object(source_object));
        }
    }
    source
        .layers
        .iter()
        .map(|layer| {
            layer
                .objects
                .slice(&source.objects)
                .iter()
                .map(object)
                .collect()
        })
        .collect()
}

/// `geometry` as it images under `transform`, within one document: a
/// placement composes with it, a grid's step vectors turn with it, and a
/// path is copied into the arena transformed.
pub fn transformed_geometry<LayerMeta, ObjectMeta>(
    doc: &mut Document<LayerMeta, ObjectMeta>,
    geometry: Geometry,
    transform: Affine2,
) -> Geometry {
    match geometry {
        Geometry::Flash {
            aperture,
            transform: flash,
        } => Geometry::Flash {
            aperture,
            transform: transform.concat(flash),
        },
        Geometry::Instance {
            block,
            transform: placement,
        } => Geometry::Instance {
            block,
            transform: transform.concat(placement),
        },
        Geometry::GridInstance {
            block,
            transform: placement,
            repeat,
        } => Geometry::GridInstance {
            block,
            transform: transform.concat(placement),
            repeat: GridRepeat {
                x_step: transform.transform_vector(repeat.x_step),
                y_step: transform.transform_vector(repeat.y_step),
                ..repeat
            },
        },
        Geometry::Stroke { path } | Geometry::Region { path } => {
            let path = if transform.is_identity() {
                path
            } else {
                let source_path = doc.arena.path(path);
                let paint = source_path.paint.scaled(transform.m00.hypot(transform.m10));
                let contours = doc
                    .arena
                    .transformed_contour_bufs(source_path.contours, transform);
                doc.push_path(paint, contours)
            };
            match geometry {
                Geometry::Stroke { .. } => Geometry::Stroke { path },
                _ => Geometry::Region { path },
            }
        }
    }
}

#[derive(Clone, Copy)]
struct InstanceExpansion<'a> {
    transform: Affine2,
    polarity: Polarity,
    /// The stage of the instance being expanded; `None` on the layer itself.
    stage: Option<PaintStage>,
    preserve_grids: bool,
    block_contains_grid: &'a [bool],
}

fn expand_object_into_layer<LayerMeta, ObjectMeta: Clone>(
    source: &Document<LayerMeta, ObjectMeta>,
    target: &mut Document<LayerMeta, ObjectMeta>,
    layer: u32,
    object: &Object<ObjectMeta>,
    expansion: InstanceExpansion<'_>,
    block_limit: usize,
) {
    let transform = expansion.transform;
    let polarity = expansion.polarity.compose(object.polarity);
    let order = PaintOrder {
        stage: expansion.stage.map_or(object.order.stage, |outer| {
            outer.of_child(object.order.stage)
        }),
    };
    let (block, placement, repeat) = match object.geometry {
        Geometry::Instance { block, transform } => (block, transform, None),
        Geometry::GridInstance {
            block,
            transform,
            repeat,
        } => (block, transform, Some(repeat)),
        geometry => {
            // The target arena starts as a clone of the source arena, so
            // source path indices resolve identically in the target.
            let geometry = transformed_geometry(target, geometry, transform);
            target.push_object(
                layer,
                Object {
                    polarity,
                    order,
                    geometry,
                    bbox: BBox::empty(),
                    meta: object.meta.clone(),
                },
            );
            return;
        }
    };
    let kind = if repeat.is_some() {
        "grid instance"
    } else {
        "instance"
    };
    let Some(block_definition) = source.blocks.get(block as usize) else {
        target.warn(format!("Skipping artwork {kind} of missing block {block}"));
        return;
    };
    if block as usize >= block_limit {
        target.warn(format!(
            "Skipping artwork {kind} of non-earlier block {block}"
        ));
        return;
    }
    let placements = match repeat {
        None => vec![placement],
        Some(_) if expansion.preserve_grids && !expansion.block_contains_grid[block as usize] => {
            let geometry = transformed_geometry(target, object.geometry, transform);
            target.push_object(
                layer,
                Object {
                    polarity,
                    order,
                    geometry,
                    bbox: BBox::empty(),
                    meta: object.meta.clone(),
                },
            );
            return;
        }
        Some(repeat) => repeat
            .offsets()
            .map(|offset| Affine2 {
                m02: placement.m02 + offset.x,
                m12: placement.m12 + offset.y,
                ..placement
            })
            .collect(),
    };
    for placement in placements {
        for child in &block_definition.objects {
            expand_object_into_layer(
                source,
                target,
                layer,
                child,
                InstanceExpansion {
                    transform: transform.concat(placement),
                    polarity,
                    stage: Some(order.stage),
                    ..expansion
                },
                block as usize,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geom::path::PathCmd;
    use crate::geom::{LineCap, StrokeStyle};

    fn rect<Meta>(doc: &mut Document<(), Meta>, x0: f64, y0: f64, x1: f64, y1: f64) -> u32 {
        doc.push_path(
            Paint::Fill {
                rule: FillRule::NonZero,
            },
            vec![ContourBuf::new(vec![
                PathCmd::move_to(Point::new(x0, y0)),
                PathCmd::line_to(Point::new(x1, y0)),
                PathCmd::line_to(Point::new(x1, y1)),
                PathCmd::line_to(Point::new(x0, y1)),
                PathCmd::close(),
            ])],
        )
    }

    #[test]
    fn an_aperture_hole_must_lie_inside_its_shape() {
        let holed = |shape, hole_diameter| Aperture {
            shape,
            hole_diameter,
        };
        let rectangle = |hole| {
            let (width, height) = (1.0, 0.4);
            holed(ApertureShape::Rectangle { width, height }, hole)
        };
        let hexagon = |hole| {
            let shape = ApertureShape::Polygon {
                diameter: 2.0,
                vertices: 6,
                rotation_degrees: 0.0,
            };
            holed(shape, hole)
        };
        assert!(rectangle(0.0).hole_fits() && rectangle(0.4).hole_fits());
        assert!(!rectangle(0.5).hole_fits());
        // A hexagon's flats sit cos 30° of the way to its vertices.
        assert!(hexagon(1.73).hole_fits() && !hexagon(1.74).hole_fits());

        let mut doc = Document::<(), ()>::new();
        doc.push_aperture(rectangle(0.4));
        assert!(doc.validate().is_ok());
        doc.push_aperture(rectangle(0.5));
        assert!(doc.validate().is_err());
    }

    #[test]
    fn expanding_scaled_instances_scales_stroke_widths() {
        let mut doc = Document::<(), ()>::new();
        let block = doc.push_block();
        let path = doc.push_path(
            Paint::Stroke(StrokeStyle::round(0.2)),
            vec![ContourBuf::new(vec![
                PathCmd::move_to(Point::new(0.0, 0.0)),
                PathCmd::line_to(Point::new(1.0, 0.0)),
            ])],
        );
        doc.push_block_object(
            block,
            Object::new(Polarity::Dark, Geometry::Stroke { path }),
        );
        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        doc.push_object(
            layer,
            Object::new(
                Polarity::Dark,
                Geometry::Instance {
                    block,
                    transform: Affine2::placement(
                        Point::new(5.0, 5.0),
                        90.0,
                        crate::geom::Mirror::NONE,
                        2.0,
                    ),
                },
            ),
        );
        normalize_bounds(&mut doc);

        let expanded = expand_instances(&doc);
        let stroke = expanded
            .objects
            .iter()
            .find_map(|object| match object.geometry {
                Geometry::Stroke { path } => expanded.arena.path(path).paint.stroke(),
                _ => None,
            })
            .expect("expanded stroke object");
        assert!((stroke.width - 0.4).abs() <= 1e-9);
    }

    #[test]
    fn preserves_nested_reusable_blocks_until_explicit_expansion() {
        let mut doc = Document::<(), ()>::new();
        let aperture = doc.push_aperture(Aperture::circle(1.0));
        let board = doc.push_block();
        doc.push_block_object(
            board,
            Object::new(
                Polarity::Clear,
                Geometry::Flash {
                    aperture,
                    transform: Affine2::IDENTITY,
                },
            ),
        );

        let array = doc.push_block();
        for x in [0.0, 2.0] {
            doc.push_block_object(
                array,
                Object::new(
                    Polarity::Clear,
                    Geometry::Instance {
                        block: board,
                        transform: Affine2::translation(Point::new(x, 0.0)),
                    },
                ),
            );
        }

        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        doc.push_object(
            layer,
            Object::new(
                Polarity::Dark,
                Geometry::Instance {
                    block: array,
                    transform: Affine2::placement(
                        Point::new(10.0, 20.0),
                        90.0,
                        crate::geom::Mirror::NONE,
                        1.0,
                    ),
                },
            ),
        );
        normalize_bounds(&mut doc);
        doc.validate().unwrap();

        assert_eq!(doc.layers[0].bbox.min, Point::new(9.5, 19.5));
        assert_eq!(doc.layers[0].bbox.max, Point::new(10.5, 22.5));

        let expanded = expand_instances(&doc);
        assert_eq!(expanded.objects.len(), 2);
        assert!(
            expanded
                .objects
                .iter()
                .all(|object| object.polarity == Polarity::Dark),
            "clear block flashes toggle polarity through every nesting level"
        );
        assert_eq!(expanded.layers[0].bbox, doc.layers[0].bbox);
    }

    #[test]
    fn attributed_composition_preserves_owner_claims_through_clear_and_overlay() {
        let mut doc = Document::<(), &'static str>::new();
        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        let object = |polarity, path, stage, meta| {
            let mut object = Object::new(polarity, Geometry::Region { path });
            object.order = PaintOrder { stage };
            object.meta = meta;
            object
        };

        let base = rect(&mut doc, 0.0, 0.0, 10.0, 10.0);
        doc.push_object(layer, object(Polarity::Dark, base, PaintStage::Base, "A"));
        let clear = rect(&mut doc, 3.0, 3.0, 7.0, 7.0);
        doc.push_object(
            layer,
            object(Polarity::Clear, clear, PaintStage::Base, "ignored"),
        );
        let overlay = rect(&mut doc, 4.0, 4.0, 6.0, 6.0);
        doc.push_object(
            layer,
            object(Polarity::Dark, overlay, PaintStage::Overlay, "B"),
        );
        let overlap = rect(&mut doc, 8.0, 8.0, 9.0, 9.0);
        doc.push_object(
            layer,
            object(Polarity::Dark, overlap, PaintStage::Overlay, "C"),
        );

        let (mut layers, diagnostics) =
            compose_owner_regions(&doc, |meta| Some(*meta), Resolution::default()).unwrap();
        assert!(diagnostics.is_empty());
        let composed = layers.remove(0);
        assert_eq!(
            composed.iter().map(|(owner, _)| *owner).collect::<Vec<_>>(),
            ["A", "B", "C"]
        );
        let owners = composed.into_iter().collect::<HashMap<_, _>>();

        assert!(owners["A"].contains_point(Point::new(2.0, 2.0)));
        assert!(!owners["A"].contains_point(Point::new(5.0, 5.0)));
        assert!(owners["B"].contains_point(Point::new(5.0, 5.0)));
        assert!(owners["A"].contains_point(Point::new(8.5, 8.5)));
        assert!(owners["C"].contains_point(Point::new(8.5, 8.5)));

        let (mut selected, diagnostics) = compose_owner_regions(
            &doc,
            |meta| (*meta != "C").then_some(*meta),
            Resolution::default(),
        )
        .unwrap();
        assert!(diagnostics.is_empty());
        let selected = selected.remove(0);
        assert_eq!(
            selected.iter().map(|(owner, _)| *owner).collect::<Vec<_>>(),
            ["A", "B"]
        );
        let selected = selected.into_iter().collect::<HashMap<_, _>>();
        assert!(!selected["A"].contains_point(Point::new(5.0, 5.0)));
        assert!(selected["B"].contains_point(Point::new(5.0, 5.0)));
    }

    #[test]
    fn a_block_placed_many_times_images_like_its_expansion() {
        let mut doc = Document::<(), ()>::new();
        let aperture = doc.push_aperture(Aperture::circle(1.0));
        let block = doc.push_block();
        let path = doc.push_path(
            Paint::Stroke(StrokeStyle::new(0.2, LineCap::Round)),
            vec![ContourBuf::new(vec![
                PathCmd::move_to(Point::new(0.0, 0.0)),
                PathCmd::line_to(Point::new(3.0, 1.0)),
            ])],
        );
        doc.push_block_object(
            block,
            Object::new(Polarity::Dark, Geometry::Stroke { path }),
        );
        doc.push_block_object(
            block,
            Object::new(
                Polarity::Dark,
                Geometry::Flash {
                    aperture,
                    transform: Affine2::translation(Point::new(3.0, 1.0)),
                },
            ),
        );
        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        for (x, degrees) in [(0.0, 0.0), (10.0, 90.0), (20.0, 0.0)] {
            doc.push_object(
                layer,
                Object::new(
                    Polarity::Dark,
                    Geometry::Instance {
                        block,
                        transform: Affine2::placement(
                            Point::new(x, 5.0),
                            degrees,
                            crate::geom::Mirror::NONE,
                            1.0,
                        ),
                    },
                ),
            );
        }
        normalize_bounds(&mut doc);

        let image =
            |doc: &Document<(), ()>| compose_layer_image(doc, Resolution::default()).unwrap();
        let shared = image(&doc);
        let expanded = image(&expand_instances(&doc));
        assert!((shared.area() - expanded.area()).abs() < 1e-9);
        assert!(shared.difference(&expanded).unwrap().area() < 1e-9);
        assert!(shared.contains_point(Point::new(9.0, 8.0)));
    }

    #[test]
    fn an_instance_stages_its_whole_block_expanded_or_not() {
        let mut doc = Document::<(), ()>::new();
        let aperture = doc.push_aperture(Aperture::circle(1.0));
        let holes = doc.push_block();
        doc.push_block_object(
            holes,
            Object::new(
                Polarity::Dark,
                Geometry::Flash {
                    aperture,
                    transform: Affine2::IDENTITY,
                },
            ),
        );
        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        let mut drilled = Object::new(
            Polarity::Dark,
            Geometry::Instance {
                block: holes,
                transform: Affine2::translation(Point::new(5.0, 5.0)),
            },
        );
        drilled.order.stage = PaintStage::FinalCutout;
        doc.push_object(layer, drilled);
        let pour = rect(&mut doc, 0.0, 0.0, 10.0, 10.0);
        doc.push_object(
            layer,
            Object::new(Polarity::Dark, Geometry::Region { path: pour }),
        );
        normalize_bounds(&mut doc);
        doc.validate().unwrap();

        let expanded = expand_instances(&doc);
        for doc in [&doc, &expanded] {
            let image = compose_layer_image(doc, Resolution::default()).unwrap();
            assert!(!image.contains_point(Point::new(5.0, 5.0)));
            assert!(image.contains_point(Point::new(2.0, 2.0)));
        }
    }

    #[test]
    fn a_path_object_must_name_a_path_of_its_own_paint() {
        let mut doc = Document::<(), ()>::new();
        let layer = doc.push_layer(Layer::new("F.Cu", LayerRole::Copper, Side::Top));
        let filled = rect(&mut doc, 0.0, 0.0, 1.0, 1.0);
        doc.push_object(
            layer,
            Object::new(Polarity::Dark, Geometry::Stroke { path: filled }),
        );
        normalize_bounds(&mut doc);
        let problems = doc.validate().unwrap_err().to_string();
        assert!(problems.contains("not stroke-painted"), "{problems}");
    }

    #[test]
    fn aperture_definitions_are_deduplicated() {
        let mut doc = Document::<(), ()>::new();

        let a = doc.push_aperture(Aperture::circle(1.5));
        let b = doc.push_aperture(Aperture::circle(1.5));
        let c = doc.push_aperture(Aperture::circle(2.0));

        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(doc.apertures.len(), 2);
    }
}
