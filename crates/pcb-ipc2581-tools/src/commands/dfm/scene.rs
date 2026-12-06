use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, ensure};
use pcb_ir::dialects::artwork::{self, Aperture, ApertureShape, Geometry, Object};
use pcb_ir::dialects::ipc::{
    ArtworkScope, ArtworkTarget, FeatureBucket, PrimitiveRef, ProfileSet,
    lower_layer_to_artwork_objects_with, process, profile_occurrences_for,
};
use pcb_ir::geom::path::{ContourBuf, stroke_to_fill};
use pcb_ir::geom::region::ContourSet;
use pcb_ir::geom::{Affine2, BBox, FillRule, LineCap, Paint, Point, Polarity, Resolution};

use super::design::Design;
use super::par_into_map;
use super::report::{
    Finding, Frame, LayoutContext, ReportPoint, RuleResult, Scene, ScenePass, Shape,
};
use super::rules::Rule;
use crate::gerber::{catalogue_aperture, standard_primitives};

pub(super) fn prepare(designs: &[Design<'_>], rules: &[Rule]) -> Result<Vec<ScenePass>> {
    let wanted = rules
        .iter()
        .flat_map(|r| r.kind.semantics().view.features)
        .collect();
    Ok(par_into_map(scene_passes(&wanted, designs)?, |mut pass| {
        pass.shapes = par_into_map(pass.shapes, |(f, mut s)| {
            s.simplify();
            (f, s)
        });
        pass
    }))
}

pub(super) fn export(
    passes: Vec<ScenePass>,
    layout: &LayoutContext,
    rules: &[RuleResult],
    frames: &[Frame],
    findings: &[Finding],
) -> Result<Scene> {
    let placed = |frame: u32, b: BBox| {
        frames[frame as usize].placements.iter().map(move |p| {
            let [m00, m10, m01, m11, m02, m12] = p.transform;
            b.transformed(Affine2 {
                m00,
                m01,
                m02,
                m10,
                m11,
                m12,
            })
        })
    };
    let mut bounds = passes
        .iter()
        .flat_map(|p| &p.shapes)
        .flat_map(|(f, s)| placed(*f, extent(s)))
        .fold(
            layout.bounding_box.map(|b| b.as_bbox()).unwrap_or_default(),
            BBox::union,
        );
    let rules: HashMap<_, _> = rules.iter().map(|r| (r.id.as_str(), r)).collect();
    for f in findings {
        let rule = rules
            .get(f.rule_id.as_str())
            .expect("checks create every finding from a configured rule");
        ensure!(
            !rule.view.spatial || !f.sites.is_empty(),
            "spatial DFM finding {} has no check-owned sites",
            f.id
        );
        for site in &f.sites {
            let sb = site.bounding_box.as_bbox();
            ensure!(
                sb.is_valid() && !sb.is_empty(),
                "DFM site {} has invalid bounds",
                site.id
            );
            bounds = placed(f.frame, sb).fold(bounds, BBox::union);
            for &feat in rule.view.features.iter().filter(|&&f| f != "stackup") {
                ensure!(
                    passes.iter().any(|p| p.feature == feat
                        && p.layer
                            .as_ref()
                            .is_none_or(|l| site.layers.iter().any(|c| c.name == *l))),
                    "DFM site {} has no matching {} context in its declared layers",
                    site.id,
                    feat
                );
            }
        }
    }
    if bounds.is_empty() {
        bounds = BBox::new(Point::ZERO, Point::new(100.0, 100.0));
    }
    ensure!(bounds.is_valid(), "DFM scene has invalid bounds");
    Ok(Scene {
        bounds: bounds.into(),
        passes,
    })
}

fn scene_passes(wanted: &BTreeSet<&str>, designs: &[Design<'_>]) -> Result<Vec<ScenePass>> {
    let design = &designs[0];
    let layout = &design.imported.geometry;
    let layers: Vec<_> = design
        .copper_layers
        .iter()
        .filter(|_| wanted.contains("copper"))
        .map(|l| (l.layer.name.clone(), "copper", "#d87822", &l.layer.name))
        .chain(
            design
                .mask_layers
                .iter()
                .filter(|_| wanted.contains("mask_openings"))
                .map(|l| {
                    (
                        format!("{} openings", l.layer.name),
                        "mask_openings",
                        "#159447",
                        &l.layer.name,
                    )
                }),
        )
        .collect();
    let primitives = standard_primitives(design.imported);
    let catalogue = |p| catalogue_aperture(&primitives, p);
    let mut passes: Vec<_> = par_into_map(layers, |(label, feature, color, layer)| {
        Ok(ScenePass {
            label,
            feature,
            color,
            layer: Some(layer.clone()),
            shapes: material(designs, &catalogue, layer)?,
        })
    })
    .into_iter()
    .collect::<Result<_>>()?;
    if wanted.contains("drills") {
        let layers: BTreeSet<_> = designs
            .iter()
            .flat_map(|d| {
                d.holes
                    .iter()
                    .map(|h| &h.layer.name)
                    .chain(d.slots.iter().map(|s| &s.layer.name))
            })
            .collect();
        for layer in layers {
            let shapes = designs
                .iter()
                .zip(0_u32..)
                .flat_map(|(d, frame)| {
                    d.holes
                        .iter()
                        .filter(|h| h.branch.is_none() && h.layer.name == *layer)
                        .map(|h| Shape::circle(h.center, h.diameter_mm))
                        .chain(
                            d.slots
                                .iter()
                                .filter(|s| s.branch.is_none() && s.layer.name == *layer)
                                .map(|s| Shape::region(&s.outline)),
                        )
                        .map(move |s| (frame, s))
                })
                .collect();
            passes.push(ScenePass {
                label: format!("{layer} drills / routes"),
                feature: "drills",
                color: "#5c7cfa",
                layer: Some(layer.clone()),
                shapes,
            });
        }
    }
    if wanted.contains("scores") {
        let layers: BTreeSet<_> = designs
            .iter()
            .flat_map(|d| d.scores.iter().map(|s| &s.layer.name))
            .collect();
        for layer in layers {
            let shapes = designs
                .iter()
                .zip(0_u32..)
                .flat_map(|(d, frame)| {
                    d.scores
                        .iter()
                        .filter(|s| s.layer.name == *layer)
                        .map(move |s| (frame, Shape::segment(s.start, s.end)))
                })
                .collect();
            passes.push(ScenePass {
                label: format!("{layer} centerlines"),
                feature: "scores",
                color: "#333333",
                layer: Some(layer.clone()),
                shapes,
            });
        }
    }
    let board = design.scope == ArtworkScope::Board;
    let outline_pass = |label: &str,
                        feature,
                        set,
                        include_cutouts: bool,
                        keep: &dyn Fn(Option<u32>) -> bool|
     -> Result<ScenePass> {
        let shapes = profile_occurrences_for(layout, set)
            .into_iter()
            .filter(|o| keep(o.instance))
            .map(|o| {
                let cutouts = include_cutouts
                    .then(|| o.profile.cutouts.slice(&layout.profile_cutouts))
                    .into_iter()
                    .flatten();
                let cs: Vec<_> = std::iter::once(o.profile.outer_path)
                    .chain(cutouts.map(|c| c.path))
                    .flat_map(|p| layout.transformed_path_contours(p, o.transform))
                    .collect();
                Ok((0, Shape::path(polylines(&cs, design.resolution, true)?)))
            })
            .collect::<Result<_>>()?;
        Ok(ScenePass {
            label: label.into(),
            feature,
            color: "#333333",
            layer: None,
            shapes,
        })
    };
    passes.push(outline_pass(
        "Physical outlines",
        "board_outlines",
        if board {
            ProfileSet::BoardOutlines
        } else {
            ProfileSet::FabricationOutlines
        },
        true,
        &|_| true,
    )?);
    if wanted.contains("array_outlines") && !board {
        let arrays: BTreeSet<_> = design
            .board_arrays
            .iter()
            .map(|a| a.instance_index)
            .collect();
        passes.push(outline_pass(
            "Array / panel outlines",
            "array_outlines",
            ProfileSet::LayoutBoundaries,
            false,
            &|i| i.is_none_or(|i| arrays.contains(&i)),
        )?);
    }
    Ok(passes)
}

fn material(
    designs: &[Design<'_>],
    catalogue: &(dyn Fn(PrimitiveRef) -> Option<Aperture> + Sync),
    layer: &str,
) -> Result<Vec<(u32, Shape)>> {
    let target = ArtworkTarget {
        catalogue,
        ..ArtworkTarget::default()
    };
    let mut shapes = Vec::new();
    for (design, frame) in designs.iter().zip(0_u32..) {
        let prepared = design
            .copper_layers
            .iter()
            .find(|c| c.layer.name == layer)
            .and_then(|c| c.scene_source.as_ref());
        let mut doc = match prepared {
            Some(doc) => Cow::Borrowed(doc),
            None => {
                let id = design
                    .imported
                    .layer_id(layer)
                    .with_context(|| format!("IPC-2581 layer '{layer}' was not found"))?;
                let root = design.placements[0];
                let mut doc =
                    design
                        .imported
                        .materialize_occurrence_layer(id, design.scope, root, &|h| h == root)?;
                process::normalize_for_artwork(&mut doc, design.resolution)?;
                Cow::Owned(doc)
            }
        };
        if doc
            .features
            .iter()
            .any(|f| f.bucket == FeatureBucket::Cutout)
        {
            process::subtract_layer_cutouts(doc.to_mut(), design.resolution)?;
            process::retain_features(doc.to_mut(), |f| f.bucket != FeatureBucket::Cutout);
        }
        if doc.features.iter().any(|f| f.polarity == Polarity::Clear) {
            process::resolve_negative_polarity(doc.to_mut(), design.resolution)?;
        }
        let mut artwork = artwork::Document::<(), ()>::new();
        let objects =
            lower_layer_to_artwork_objects_with(&doc, 0, &mut artwork, &target, &|_, _| ());
        let mut own = Vec::new();
        draw(
            &artwork,
            &objects,
            Affine2::IDENTITY,
            design.resolution,
            &mut own,
        )
        .with_context(|| format!("failed to draw DFM scene layer {layer}"))?;
        shapes.extend(
            own.into_iter()
                .filter(|s| s.kind != "region" || !s.paths.is_empty())
                .map(|s| (frame, s)),
        );
    }
    Ok(shapes)
}

fn draw(
    artwork: &artwork::Document,
    objects: &[Object],
    at: Affine2,
    res: Resolution,
    shapes: &mut Vec<Shape>,
) -> Result<()> {
    for obj in objects {
        match obj.geometry {
            Geometry::Flash {
                aperture,
                transform,
            } => shapes.push(flash(
                &artwork.apertures[aperture as usize],
                at.concat(transform),
                res,
            )?),
            Geometry::Stroke { path } | Geometry::Region { path } => {
                let p = &artwork.arena.paths[path as usize];
                let cs: Vec<_> = artwork
                    .arena
                    .path_contours(p)
                    .into_iter()
                    .map(|c| c.transformed(at))
                    .collect();
                shapes.push(match p.paint {
                    Paint::Fill { rule } => {
                        Shape::region(&ContourSet::from_contours(&cs, rule, res)?)
                    }
                    Paint::Stroke(st) if st.cap == LineCap::Round => {
                        Shape::stroke(polylines(&cs, res, false)?, st.width * at.max_scale())
                    }
                    Paint::Stroke(mut st) => {
                        st.width *= at.max_scale();
                        let out = stroke_to_fill(&cs, st, res.accuracy)?.unwrap_or_default();
                        Shape::region(&ContourSet::from_contours(&out, FillRule::NonZero, res)?)
                    }
                    Paint::None => anyhow::bail!("scene material paints every path"),
                });
            }
            Geometry::Instance { block, transform } => draw(
                artwork,
                &artwork.blocks[block as usize].objects,
                at.concat(transform),
                res,
                shapes,
            )?,
            Geometry::GridInstance {
                block,
                transform,
                repeat,
            } => {
                let blk = &artwork.blocks[block as usize].objects;
                for off in repeat.offsets() {
                    draw(
                        artwork,
                        blk,
                        at.concat(Affine2::translation(off).concat(transform)),
                        res,
                        shapes,
                    )?;
                }
            }
        }
    }
    Ok(())
}

fn flash(ap: &Aperture, at: Affine2, res: Resolution) -> Result<Shape> {
    let pt = |x: f64, y: f64| ReportPoint::from(at.transform_point(Point::new(x, y)));
    let scale = at.max_scale();
    let reg = |cs: Vec<ContourBuf>, rule| -> Result<Shape> {
        let cs: Vec<_> = cs.into_iter().map(|c| c.transformed(at)).collect();
        Ok(Shape::region(&ContourSet::from_contours(&cs, rule, res)?))
    };
    Ok(match ap.shape {
        _ if ap.hole_diameter > 0.0 => reg(ap.contours(), FillRule::EvenOdd)?,
        ApertureShape::Circle { diameter } => {
            Shape::circle(at.transform_point(Point::ZERO), diameter * scale)
        }
        ApertureShape::Obround { width, height } => {
            let h = (width - height).abs() / 2.0;
            let ends = if width >= height {
                [pt(-h, 0.0), pt(h, 0.0)]
            } else {
                [pt(0.0, -h), pt(0.0, h)]
            };
            Shape::stroke(vec![ends.to_vec()], width.min(height) * scale)
        }
        ApertureShape::Rectangle { width, height }
        | ApertureShape::RoundRect { width, height, .. } => {
            let r = match ap.shape {
                ApertureShape::RoundRect { radius, .. } => radius.min(width.min(height) / 2.0),
                _ => 0.0,
            };
            let (x, y) = (width / 2.0 - r, height / 2.0 - r);
            let ring = vec![pt(-x, -y), pt(x, -y), pt(x, y), pt(-x, y)];
            if r > 0.0 {
                Shape::rounded(ring, 2.0 * r * scale)
            } else {
                Shape::polygon(ring)
            }
        }
        ApertureShape::Contour {
            ref outline,
            fill_rule,
        } => reg(vec![outline.clone()], fill_rule)?,
        ApertureShape::Polygon { .. } => reg(ap.contours(), FillRule::EvenOdd)?,
    })
}

fn polylines(
    contours: &[ContourBuf],
    resolution: Resolution,
    close: bool,
) -> Result<Vec<Vec<ReportPoint>>> {
    let tol = resolution.accuracy.max_error_mm();
    contours
        .iter()
        .map(|c| {
            let mut line: Vec<_> = c.segments().next().map(|s| s.start()).into_iter().collect();
            for s in c.segments() {
                line.extend(s.chords(tol)?.0);
            }
            if close && line.first() != line.last() {
                line.extend(line.first().copied());
            }
            Ok(line.into_iter().map(ReportPoint::from).collect())
        })
        .collect()
}

fn extent(shape: &Shape) -> BBox {
    let pt = |p: ReportPoint| Point::new(p.x, p.y);
    let half = shape.width_mm.or(shape.diameter).unwrap_or(0.0) / 2.0;
    shape
        .paths
        .iter()
        .flatten()
        .copied()
        .chain(shape.center)
        .chain(shape.start)
        .chain(shape.end)
        .map(pt)
        .chain(
            shape
                .bounding_box
                .into_iter()
                .flat_map(|b| [pt(b.min), pt(b.max)]),
        )
        .fold(BBox::empty(), |b, p| b.union(BBox::new(p, p)))
        .expand(half)
}

#[cfg(test)]
mod tests {
    use super::super::fixtures;
    use super::*;

    const MASK_BOARD: &str = r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
      <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="F.Mask"/></Content>
      <Ecad><CadHeader units="MILLIMETER"/><CadData>
        <Layer name="F.Mask" layerFunction="SOLDERMASK" side="TOP" polarity="POSITIVE"/>
        <Step name="board" type="BOARD"><Datum x="0" y="0"/>
          <Profile><Polygon><PolyBegin x="-20" y="-20"/><PolyStepSegment x="20" y="-20"/><PolyStepSegment x="20" y="20"/><PolyStepSegment x="-20" y="20"/><PolyStepSegment x="-20" y="-20"/></Polygon></Profile>
          <LayerFeature layerRef="F.Mask">
            <Set polarity="POSITIVE"><Features><Contour><Polygon><PolyBegin x="-10" y="-10"/><PolyStepSegment x="10" y="-10"/><PolyStepSegment x="10" y="10"/><PolyStepSegment x="-10" y="10"/><PolyStepSegment x="-10" y="-10"/></Polygon></Contour></Features></Set>
            <Set polarity="NEGATIVE"><Features><Contour><Polygon><PolyBegin x="-2" y="-2"/><PolyStepSegment x="2" y="-2"/><PolyStepSegment x="2" y="2"/><PolyStepSegment x="-2" y="2"/><PolyStepSegment x="-2" y="-2"/></Polygon></Contour></Features></Set>
          </LayerFeature>
        </Step>
      </CadData></Ecad>
    </IPC-2581>"#;

    #[test]
    fn negative_polarity_is_resolved_into_dark_material() {
        let rules = fixtures::rules(&fixtures::pdk(
            "[[rules.soldermask.web]]\nid = \"mask-web\"\nlimit = { minimum = \"0.1 mm\" }",
        ));
        let imported = fixtures::import(MASK_BOARD);
        let design = Design::board(&imported, &rules, Resolution::default());
        let primitives = standard_primitives(&imported);
        let catalogue = |primitive| catalogue_aperture(&primitives, primitive);
        let shapes = material(std::slice::from_ref(&design), &catalogue, "F.Mask").unwrap();
        let [(0, opening)] = shapes.as_slice() else {
            panic!("one opening: {shapes:?}");
        };
        assert_eq!(opening.kind, "region");
        assert_eq!(opening.paths.len(), 2, "the clear square is a hole");
    }

    #[test]
    fn a_slot_alone_on_copper_paints_no_copper() {
        let imported = fixtures::import(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="board"/><LayerRef name="F.Cu"/><LayerRef name="ROUT"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="F.Cu" layerFunction="CONDUCTOR" side="TOP" polarity="POSITIVE"/>
            <Layer name="ROUT" layerFunction="ROUT" side="ALL" polarity="POSITIVE"><Span fromLayer="F.Cu" toLayer="F.Cu"/></Layer>
            <Step name="board" type="BOARD">
              <LayerFeature layerRef="ROUT"><Set>
                <SlotCavity name="S1" platingStatus="PLATED" plusTol="0" minusTol="0"><Location x="10" y="20"/><Oval width="1.8" height="0.6"/></SlotCavity>
              </Set></LayerFeature>
            </Step>
          </CadData></Ecad>
        </IPC-2581>"#,
        );
        let rules = fixtures::rules(&fixtures::pdk(
            "[[rules.copper.clearance]]\nid = \"clearance\"\nlimit = { minimum = \"0.1 mm\" }",
        ));
        let design = Design::board(&imported, &rules, Resolution::default());
        let primitives = standard_primitives(&imported);
        let catalogue = |primitive| catalogue_aperture(&primitives, primitive);
        assert!(
            material(std::slice::from_ref(&design), &catalogue, "F.Cu")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn drills_are_drawn_once_in_their_step_frame() {
        let resolution = Resolution::default();
        let imported = fixtures::import(
            r#"<IPC-2581 revision="C" xmlns="http://webstds.ipc.org/2581">
          <Content roleRef="owner"><FunctionMode mode="FABRICATION"/><StepRef name="panel"/><LayerRef name="DRILL"/></Content>
          <Ecad><CadHeader units="MILLIMETER"/><CadData>
            <Layer name="DRILL" layerFunction="DRILL" side="ALL" polarity="POSITIVE"/>
            <Step name="board" type="BOARD">
              <LayerFeature layerRef="DRILL"><Set><Hole name="via" diameter="1" platingStatus="VIA" x="40" y="-30"/></Set></LayerFeature>
            </Step>
            <Step name="panel" type="PALLET">
              <StepRepeat stepRef="board" x="100" y="0" nx="3" ny="1" dx="50" dy="0"/>
              <LayerFeature layerRef="DRILL"><Set><Hole name="tooling" diameter="3" platingStatus="NONPLATED" x="5" y="5"/></Set></LayerFeature>
            </Step>
          </CadData></Ecad>
        </IPC-2581>"#,
        );
        let rules = fixtures::rules(&fixtures::pdk(
            "[[rules.drilling.hole_diameter]]\nid = \"via\"\nselect = { hole = \"via\" }\nlimit = { minimum = \"0.1 mm\" }",
        ));
        let designs =
            Design::frames(&imported, ArtworkScope::ArrayFlattened, &rules, resolution).unwrap();
        let passes = scene_passes(&BTreeSet::from(["drills"]), &designs).unwrap();
        let drills = passes.iter().find(|pass| pass.feature == "drills").unwrap();
        let mut holes = drills
            .shapes
            .iter()
            .map(|(frame, shape)| (*frame, shape.center.unwrap().x, shape.diameter.unwrap()))
            .collect::<Vec<_>>();
        holes.sort_by_key(|hole| hole.0);
        assert_eq!(
            holes,
            [(0, 5.0, 3.0), (1, 40.0, 1.0)],
            "the via once, in the board's frame"
        );
        assert_eq!(designs[1].placements.len(), 3);
    }
}
