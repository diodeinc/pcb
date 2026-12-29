//! An IPC-2581 board as a 3D [`Scene`]: the board body with the holes
//! through it, the outer copper, the solder mask and the legend in the
//! file's colours, and every fitted part with the STEP models
//! `pcb ipc embed-models` put in the file. [`export`] writes it as a STEP
//! assembly with pcb-step's writer.
//!
//! The scene is laid out as pcb-step lays out a KiCad board: millimetres in
//! the board step's frame, y up, the dielectric from z = 0 up and the outer
//! copper outside it, the mask and legend as faces just above the copper.

use std::collections::BTreeMap;
use std::io::Write;

use anyhow::{Context, Result, bail};
use glam::{DVec2, DVec3};
use ipc2581::Ipc2581;
use ipc2581::types::LayerFunction;
use pcb_ir::dialects::assembly::{Population, Scope};
use pcb_ir::dialects::ipc::analysis::board_step;
use pcb_ir::dialects::ipc::{
    ArtworkScope, Design, FeatureKind, LayerId, PlatingKind, ProfileSet, profile_occurrences_for,
};
use pcb_ir::dialects::placement::{PlacementMount, PlacementSide, lower_single_board};
use pcb_ir::dialects::{LayerRole, Side};
use pcb_ir::geom::{ContourSet, FillRule, Resolution};
use pcb_ir::import::ipc2581::import_design;
use pcb_step::scene::{
    Component, DEFAULT_CORE_COLOR, Face, Layer, LayerKind, MASK_ABOVE_SURFACE, Model, Prism,
    SILK_ABOVE_SURFACE, Scene, Shape, Solid, model_transform,
};
use pcb_step::{
    Coverage, LoadedModel, ModelCoverage, ModelError, ModelFile, ModelFormat, Report, Status,
};
use serde_json::{Value, json};

use crate::BoardSide;
use crate::accessors::{IpcAccessor, StackupDetails, StackupLayerInfo, StackupLayerType};
use crate::geometry::composite::{design_style, outer_copper};
use crate::layers::{ir_side, layer_role};
use crate::models::{component_model_refs, extract_step_models};

/// Outer copper a stackup leaves unsaid: one ounce.
const DEFAULT_COPPER_MM: f64 = 0.035;
/// How much of the mask and legend lets what is under it show, as pcb-step
/// draws a KiCad board's.
const MASK_TRANSPARENCY: f64 = 0.17;
const SILK_TRANSPARENCY: f64 = 0.1;

/// A board's scene and the STEP files its parts use.
pub struct IpcScene {
    pub scene: Scene,
    pub models: EmbeddedModels,
    /// What a `pcb-scene` manifest says of the board and its parts, for a
    /// writer that carries one. The scene's coverage indexes `footprints`,
    /// whose `models` are the writer's to add.
    pub manifest: Value,
}

/// STEP files by lowercase hex SHA-256; each of a scene's models has the
/// path `<sha256>.step`.
pub struct EmbeddedModels(pub BTreeMap<String, Vec<u8>>);

impl EmbeddedModels {
    /// The bytes of one of [`Scene::models`].
    pub fn load(&self, file: &ModelFile) -> Result<LoadedModel, ModelError> {
        let sha = file.path.strip_suffix(".step").unwrap_or(&file.path);
        let bytes = self
            .0
            .get(sha)
            .ok_or_else(|| ModelError::Absent("not embedded in the IPC-2581 file".to_owned()))?;
        Ok(LoadedModel {
            bytes: bytes.clone(),
            format: ModelFormat::Step,
        })
    }
}

/// Write the board of `xml` as a STEP assembly named `name`.
pub fn export(
    xml: &str,
    name: &str,
    resolution: Resolution,
    sink: &mut dyn Write,
) -> Result<Report> {
    let IpcScene {
        mut scene, models, ..
    } = scene(xml, resolution)?;
    let mut report = Report::default();
    let load = |file: &ModelFile| models.load(file);
    pcb_step::export_scene(&mut scene, &load, name, sink, &mut report)?;
    Ok(report)
}

/// The board of `xml` as a scene.
pub fn scene(xml: &str, resolution: Resolution) -> Result<IpcScene> {
    let ipc = Ipc2581::parse(xml).context("Failed to parse IPC-2581 XML")?;
    let design = import_design(&ipc, resolution).context("Failed to import IPC-2581 design")?;
    // The board's own components, wherever its array puts others. Their
    // models' payloads come from the same step, and so must the outline.
    let assembly = design.assembly_document(Scope::Board)?;
    let step = assembly
        .root_step
        .and_then(|index| assembly.steps.get(index as usize))
        .context("IPC-2581 design has no board step")?;
    let outline_step = board_step(&design.geometry).map(|(_, step)| step.source_step_ref);
    if outline_step.map(|symbol| design.resolve(symbol)) != Some(step.name.as_str()) {
        bail!("IPC-2581 board outline and components come from different steps");
    }
    let (layers, models) = rayon::join(
        || layers(&ipc, &design, resolution),
        || extract_step_models(xml, &step.name),
    );
    let (layers, surface, board) = layers?;
    let models = models?;

    let mut scene = empty_scene();
    scene.layers = layers;
    let mut footprints = Vec::new();
    for (index, placement) in lower_single_board(&assembly)?
        .components
        .into_iter()
        .enumerate()
    {
        let back = placement.side == PlacementSide::Bottom;
        // IPC-2581 turns a part and then mirrors it in X, so a footprint
        // KiCad has on the bottom at orientation `o` is written `-o - 180`.
        let rotation = match placement.mirror {
            true => 180.0 - placement.rotation_degrees,
            false => placement.rotation_degrees,
        };
        let dnp = placement.population == Population::DoNotPopulate;
        footprints.push(json!({
            "reference": placement.designator,
            "libId": placement.package,
            "value": placement.value,
            "side": if back { "back" } else { "front" },
            "at": [placement.at.x, placement.at.y],
            "rotation": rotation,
            "dnp": dnp,
            "mount": match placement.mount {
                PlacementMount::Smt => "smd",
                PlacementMount::ThroughHole => "through_hole",
                _ => "unspecified",
            },
            "models": [],
        }));
        if dnp {
            continue;
        }
        let attributes =
            &assembly.components[placement.id.component.0 as usize].nonstandard_attributes;
        let refs =
            component_model_refs((attributes.iter()).filter_map(|attribute| {
                Some((attribute.name.as_str(), attribute.value.as_deref()?))
            }))?;
        for model in &refs {
            scene.coverage.models.push(ModelCoverage {
                footprint: index,
                reference: placement.designator.clone(),
                model: model.sha256.clone(),
                status: Status::Rendered,
                detail: None,
            });
            let file = ModelFile::new(format!("{}.step", model.sha256));
            let scale = DVec3::from_array(model.scale);
            let model_index =
                match (scene.models.iter()).position(|m| m.file == file && m.scale == scale) {
                    Some(i) => i,
                    None => {
                        scene.models.push(Model { file, scale });
                        scene.models.len() - 1
                    }
                };
            scene.components.push(Component {
                model: model_index,
                reference: placement.designator.clone(),
                footprint: index,
                coverage: scene.coverage.models.len() - 1,
                transform: model_transform(
                    DVec2::new(placement.at.x, placement.at.y),
                    rotation,
                    back,
                    DVec3::from_array(model.offset_mm),
                    DVec3::from_array(model.rotate_deg),
                    surface,
                ),
            });
        }
    }
    Ok(IpcScene {
        scene,
        models: EmbeddedModels(models.models),
        manifest: json!({
            "schema": pcb_step::manifest::SCHEMA,
            "board": board,
            "footprints": footprints,
        }),
    })
}

/// The `board` of a scene's manifest. Its copper is what the scene draws,
/// the outer layers; its stackup is the file's, top first.
fn board_manifest(design: &Design, stackup: &StackupDetails, section: &BoardSection) -> Value {
    let name = |side: usize| {
        let layer = design.layer_definition(section.copper[side]?)?;
        Some(design.resolve(layer.name))
    };
    let mut layers: Vec<Value> = (stackup.layers.iter())
        .map(|layer| {
            let definition = design
                .layer_id(&layer.name)
                .and_then(|id| design.layer_definition(id));
            json!({
                "name": layer.name,
                "kind": match layer.layer_type {
                    StackupLayerType::Conductor => "Copper",
                    StackupLayerType::Soldermask => "SolderMask",
                    kind if kind.is_dielectric() => "Dielectric",
                    _ => match definition.map(|layer| layer_role(layer.layer_function)) {
                        Some(LayerRole::Legend) => "Silkscreen",
                        Some(LayerRole::Paste) => "SolderPaste",
                        _ => "Other",
                    },
                },
                "side": match definition.map(|layer| ir_side(layer.side)) {
                    Some(Side::Top) => Some("Front"),
                    Some(Side::Bottom) => Some("Back"),
                    _ => None,
                },
                "thickness": layer.thickness_mm,
                "material": layer.material,
                "epsilonR": layer.dielectric_constant,
                "lossTangent": layer.loss_tangent,
                "dielectricForm": match layer.layer_type {
                    StackupLayerType::DielectricCore => Some("core"),
                    StackupLayerType::DielectricPrepreg => Some("prepreg"),
                    _ => None,
                },
            })
        })
        .collect();
    // A file may list its stackup from either end. The layers' sides say
    // which: each pair of rows is in order, out of order, or says nothing.
    let ranks: Vec<i32> = (layers.iter())
        .map(|layer| match layer["side"].as_str() {
            Some("Front") => 0,
            Some("Back") => 2,
            _ => 1,
        })
        .collect();
    let order: i32 = (ranks.iter().enumerate())
        .flat_map(|(i, above)| {
            ranks[i + 1..]
                .iter()
                .map(move |below| (below - above).signum())
        })
        .sum();
    if order < 0 {
        layers.reverse();
    }
    let (bottom, top) = section.surface;
    json!({
        "thickness": top - bottom,
        // A side without copper keeps its place under KiCad's name for it.
        "copperLayers": [name(0).unwrap_or("F.Cu"), name(1).unwrap_or("B.Cu")],
        "copperZ": [[section.core, top], [bottom, 0.0]],
        "stackup": (!layers.is_empty()).then(|| json!({ "layers": layers })),
    })
}

fn empty_scene() -> Scene {
    Scene {
        models: Vec::new(),
        components: Vec::new(),
        proxies: Vec::new(),
        layers: Vec::new(),
        coverage: Coverage::default(),
        synthetic_outline: false,
    }
}

fn layers_of(design: &Design, role: LayerRole, side: Side) -> impl Iterator<Item = LayerId> + '_ {
    design
        .layer_definitions
        .iter()
        .enumerate()
        .filter(move |(_, layer)| {
            layer_role(layer.layer_function) == role && ir_side(layer.side) == side
        })
        .map(|(index, _)| LayerId(index as u32))
}

pub(crate) struct BoardSection {
    copper: [Option<LayerId>; 2],
    core: f64,
    /// Bottom and top mounting planes in the STEP scene, in mm.
    pub(crate) surface: (f64, f64),
    /// Structural span without any assumed foil thicknesses.
    pub(crate) measured_span_mm: Option<f64>,
}

pub(crate) fn board_section(design: &Design, stackup: &StackupDetails) -> Option<BoardSection> {
    let layers = &stackup.layers;
    let conductor = |layer: &StackupLayerInfo| layer.layer_type == StackupLayerType::Conductor;
    let outer = [
        layers.iter().position(conductor),
        layers.iter().rposition(conductor),
    ];
    let thickness = |layer: &StackupLayerInfo| {
        let mm = layer.thickness_mm?;
        (mm.is_finite() && mm >= 0.0 && (mm > 0.0 || !conductor(layer))).then_some(mm)
    };
    // Prefer this region's foil. A declaration alone lets STEP draw a
    // default foil, but only a matching stackup end supplies a measurement.
    let ends = outer.map(|i| design.layer_id(&layers[i?].name));
    let copper = [Side::Top, Side::Bottom].map(|side| {
        layers_of(design, LayerRole::Copper, side).min_by_key(|id| !ends.contains(&Some(*id)))
    });
    let faces = copper.map(|id| outer[ends.iter().position(|end| *end == id)?]);
    let inner = match faces {
        [Some(a), Some(b)] => {
            let (first, last) = (a.min(b), a.max(b));
            let between = &layers[first + 1..last];
            let separated = between.split(conductor).all(|gap| {
                gap.iter()
                    .any(|l| l.layer_type.is_dielectric() && thickness(l).is_some_and(|t| t > 0.0))
            });
            between
                .iter()
                .map(thickness)
                .sum::<Option<f64>>()
                .filter(|_| separated)
        }
        [Some(_), None] | [None, Some(_)] if outer[0] == outer[1] && copper.contains(&None) => {
            layers
                .iter()
                .filter(|l| l.layer_type.is_dielectric())
                .map(thickness)
                .sum::<Option<f64>>()
                .filter(|t| *t > 0.0)
        }
        _ => None,
    };
    // STEP may draw default foils, but stiffness needs measured values.
    let foil = [0, 1].map(|i| match copper[i] {
        None => Some(0.0),
        Some(_) => thickness(&layers[faces[i]?]),
    });
    let measured_span_mm = inner.and_then(|core| Some(core + foil[0]? + foil[1]?));
    let foil = foil.map(|mm| mm.unwrap_or(DEFAULT_COPPER_MM));
    let core = inner.or_else(|| stackup.overall_thickness_mm.map(|t| t - foil[0] - foil[1]))?;
    Some(BoardSection {
        copper,
        core,
        surface: (-foil[1], core + foil[0]),
        measured_span_mm,
    })
}

/// The body, outer copper, legend and mask, the board's surfaces
/// `(bottom, top)`, and its [`board_manifest`].
fn layers(
    ipc: &Ipc2581,
    design: &Design,
    resolution: Resolution,
) -> Result<(Vec<Layer>, (f64, f64), Value)> {
    // Which stackup a board uses is a region association this does not read.
    if design.stackups.len() != 1 {
        bail!("IPC-2581 design must have exactly one stackup");
    }
    let accessor = IpcAccessor::new(ipc);
    let stackup = accessor
        .stackup_details()
        .context("IPC-2581 design has no stackup")?;
    let section = board_section(design, &stackup).context("IPC-2581 stackup has no thickness")?;
    let manifest = board_manifest(design, &stackup, &section);
    let BoardSection {
        copper,
        core,
        surface,
        ..
    } = section;
    let sides = [Side::Top, Side::Bottom];

    let profile =
        ContourSet::from_contours(&profile_contours(design), FillRule::EvenOdd, resolution)?;
    let (through, drills) = holes(design, resolution)?;
    let style = sides.map(|side| {
        design_style(
            &accessor,
            match side {
                Side::Top => BoardSide::Top,
                _ => BoardSide::Bottom,
            },
        )
    });
    let color = |rgb: u32| {
        let [_, r, g, b] = rgb.to_be_bytes();
        [r, g, b].map(|channel| f64::from(channel) / 255.0)
    };

    let mut layers = vec![Layer {
        kind: LayerKind::Body,
        color: DEFAULT_CORE_COLOR,
        transparency: None,
        shape: Shape::Solids(
            Solid::of_region(&profile.difference(&through)?)
                .into_iter()
                .map(|solid| prism(0.0, core, solid))
                .collect(),
        ),
    }];
    for (index, side) in sides.into_iter().enumerate() {
        let Some(layer) = copper[index] else { continue };
        let region = design
            .composed_layer_image(layer, ArtworkScope::Board, resolution)?
            .intersection(&profile)?
            .difference(&drills[index])?;
        let (z0, z1) = match side {
            Side::Top => (core, surface.1),
            _ => (surface.0, 0.0),
        };
        layers.push(Layer {
            kind: LayerKind::Copper {
                layer: index as u32,
            },
            color: color(style[index].finish.color),
            transparency: None,
            shape: Shape::Solids(
                (Solid::of_region(&region).into_iter())
                    .map(|solid| prism(z0, z1, solid))
                    .collect(),
            ),
        });
    }
    let face = |side: Side, above: f64, region: &ContourSet| Shape::Faces {
        z: match side {
            Side::Top => surface.1 + above,
            _ => surface.0 - above,
        },
        up: side == Side::Top,
        faces: Face::of_region(region),
    };
    let image = |role: LayerRole, side: Side| {
        let images = layers_of(design, role, side)
            .map(|layer| design.composed_layer_image(layer, ArtworkScope::Board, resolution))
            .collect::<Result<Vec<_>>>()?;
        Ok::<_, anyhow::Error>(ContourSet::union_all(resolution, images)?)
    };
    for (index, side) in sides.into_iter().enumerate() {
        let legend = image(LayerRole::Legend, side)?
            .intersection(&profile)?
            .difference(&drills[index])?;
        if !legend.is_empty() {
            layers.push(Layer {
                kind: LayerKind::Silkscreen {
                    front: side == Side::Top,
                },
                color: color(style[index].legend.color),
                transparency: Some(SILK_TRANSPARENCY),
                shape: face(side, SILK_ABOVE_SURFACE, &legend),
            });
        }
    }
    for (index, side) in sides.into_iter().enumerate() {
        if layers_of(design, LayerRole::Soldermask, side)
            .next()
            .is_none()
        {
            continue;
        }
        // The mask image is where the mask is open.
        let mask = profile
            .difference(&image(LayerRole::Soldermask, side)?)?
            .difference(&drills[index])?;
        layers.push(Layer {
            kind: LayerKind::Soldermask {
                front: side == Side::Top,
            },
            color: color(style[index].mask.color),
            transparency: Some(MASK_TRANSPARENCY),
            shape: face(side, MASK_ABOVE_SURFACE, &mask),
        });
    }
    // A STEP part needs a shape: a side with no copper, or with its mask
    // open everywhere, has none of it.
    layers.retain(|layer| match &layer.shape {
        Shape::Solids(prisms) => !prisms.is_empty(),
        Shape::Faces { faces, .. } => !faces.is_empty(),
    });
    if layers
        .first()
        .is_none_or(|layer| layer.kind != LayerKind::Body)
    {
        bail!("IPC-2581 board profile is empty");
    }
    Ok((layers, surface, manifest))
}

fn prism(z0: f64, z1: f64, solid: Solid) -> Prism {
    Prism {
        z0,
        z1,
        net: 0,
        solid,
    }
}

/// The board profile's outer edges and cutouts.
fn profile_contours(design: &Design) -> Vec<pcb_ir::geom::ContourBuf> {
    let geometry = &design.geometry;
    profile_occurrences_for(geometry, ProfileSet::BoardOutlines)
        .iter()
        .flat_map(|occurrence| {
            let cutouts = occurrence.profile.cutouts.slice(&geometry.profile_cutouts);
            std::iter::once(occurrence.profile.outer_path)
                .chain(cutouts.iter().map(|cutout| cutout.path))
                .flat_map(|path| geometry.transformed_path_contours(path, occurrence.transform))
        })
        .collect()
}

/// The holes of `design`: `(through, open)`. `through` cuts the body:
/// plated and unplated holes and slots through the board, but not vias,
/// which KiCad's STEP export leaves in the body, or a blind hole. `open` is
/// each side's, top first, holes that open onto it and so through its copper,
/// mask and legend; a capped via's copper seals it.
fn holes(design: &Design, resolution: Resolution) -> Result<(ContourSet, [ContourSet; 2])> {
    let outer = outer_copper(design)?;
    let (mut through, mut open) = (Vec::new(), [Vec::new(), Vec::new()]);
    for (index, layer) in design.layer_definitions.iter().enumerate() {
        if !matches!(
            layer.layer_function,
            LayerFunction::Drill | LayerFunction::Rout
        ) {
            continue;
        }
        for occurrence in design.feature_occurrences(LayerId(index as u32), ArtworkScope::Board)? {
            let feature = design
                .feature_definition(occurrence.id.feature)
                .context("hole references a missing feature definition")?;
            if !matches!(feature.kind, FeatureKind::Hole | FeatureKind::Slot) {
                continue;
            }
            let region = design.feature_region(occurrence, resolution)?;
            let opens = outer.map(|surface| {
                (design.span_opens_onto(feature.intent.span, surface, outer)).unwrap_or(true)
            });
            let plating = feature.intent.plating;
            if opens == [true, true]
                && !matches!(plating, PlatingKind::Via | PlatingKind::ViaCapped)
            {
                through.push(region.clone());
            }
            if plating != PlatingKind::ViaCapped {
                for (open, opens) in open.iter_mut().zip(opens) {
                    if opens {
                        open.push(region.clone());
                    }
                }
            }
        }
    }
    let [top, bottom] = open.map(|open| ContourSet::union_all(resolution, open));
    Ok((ContourSet::union_all(resolution, through)?, [top?, bottom?]))
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use glam::DVec3;
    use sha2::{Digest, Sha256};

    use super::*;

    /// A 2 × 2 × 1.51 mm box.
    const STEP: &[u8] = include_bytes!("../../pcb-gltf/tests/fixtures/authored-materials.step");

    /// The assembly report's board, repeated in a panel that places a part of
    /// its own: U1 on top at 17 degrees, a part on the bottom that KiCad has at
    /// 135 degrees, LOGO not populated, all with a model, a plated hole at
    /// (6, 2), a blind one from the top at (4, 6) and vias.
    fn file() -> (String, String) {
        let sha = hex::encode(Sha256::digest(STEP));
        let payload =
            base64::engine::general_purpose::STANDARD.encode(zstd::encode_all(STEP, 3).unwrap());
        let model = format!(
            r#"<NonstandardAttribute name="diode.model.0.sha256" type="STRING" value="{sha}"/>"#
        );
        let xml = include_str!("assembly/testdata/report.xml")
            .replacen(
                r#"<Step name="board" type="BOARD">"#,
                &format!(
                    r#"<Stackup name="s" overallThickness="1.2" whereMeasured="MASK"/>
      <Step name="board" type="BOARD">
        <NonstandardAttribute name="diode.model.{sha}" type="STRING" value="{payload}"/>"#
                ),
                1,
            )
            .replace(
                r#"part="part-u1" layerRef="TOP" mountType="SMT">"#,
                &format!(r#"part="part-u1" layerRef="TOP" mountType="SMT">{model}"#),
            )
            .replace(
                r#"part="artwork" layerRef="BOTTOM" mountType="OTHER">"#,
                &format!(r#"part="artwork" layerRef="BOTTOM" mountType="OTHER">{model}"#),
            )
            .replace(
                r#"<Component refDes="LOGO""#,
                &format!(
                    r#"<Component refDes="R9" packageRef="pkg-smt" part="part-u2" layerRef="BOTTOM" mountType="SMT">{model}<Xform rotation="-315" mirror="true"/><Location x="7" y="3"/></Component>
        <Component refDes="LOGO""#
                ),
            )
            .replace(
                r#"angle="13" mirror="true"/>"#,
                &format!(
                    r#"angle="13" mirror="true"/>
        <Component refDes="FID1" packageRef="pkg-smt" part="part-u2" layerRef="TOP" mountType="SMT">{model}<Location x="2" y="2"/></Component>"#
                ),
            )
            .replace(
                r#"<LayerFeature layerRef="DRILL">"#,
                r#"<LayerFeature layerRef="BLIND">
          <Set><Hole name="B1" diameter="0.6" platingStatus="PLATED" plusTol="0" minusTol="0" x="4" y="6"/></Set>
        </LayerFeature>
        <LayerFeature layerRef="DRILL">
          <Set><Hole name="J1-H" diameter="0.4" platingStatus="PLATED" plusTol="0" minusTol="0" x="6" y="2"/></Set>"#,
            )
            .replace(
                r#"<Layer name="DRILL""#,
                r#"<Layer name="IN1" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="BLIND" layerFunction="DRILL" side="ALL" polarity="POSITIVE">
        <Span fromLayer="TOP" toLayer="IN1"/>
      </Layer>
      <Layer name="DRILL""#,
            );
        (xml, sha)
    }

    fn built(xml: &str) -> IpcScene {
        scene(xml, Resolution::default()).unwrap()
    }

    fn solids(scene: &Scene, kind: LayerKind) -> Vec<&Prism> {
        (scene.layers.iter())
            .filter(|layer| layer.kind == kind)
            .flat_map(|layer| match &layer.shape {
                Shape::Solids(prisms) => prisms.iter().collect(),
                Shape::Faces { .. } => Vec::new(),
            })
            .collect()
    }

    #[test]
    fn places_each_part_on_its_side_of_the_board() {
        let IpcScene {
            scene,
            models,
            manifest,
        } = built(&file().0);
        let round = |v: f64| (v * 1e6).round() / 1e6;
        // U1 on top at 17 degrees, R9 on the bottom at KiCad's 135, each on
        // the copper surface; not LOGO, which is not fitted, or the panel's FID1.
        let parts: Vec<_> = (scene.components.iter())
            .map(|component| {
                let at = component.transform.transform_point3(DVec3::ZERO);
                let x = component.transform.transform_vector3(DVec3::X);
                let angle = round(x.y.atan2(x.x).to_degrees().rem_euclid(360.0));
                let at = (round(at.x), round(at.y), round(at.z));
                (component.reference.as_str(), at, angle)
            })
            .collect();
        let (top, bottom) = (1.13 + 0.035 + 0.05, -0.035 - 0.05);
        assert_eq!(
            parts,
            [
                ("U1", (2.0, 2.0, round(top)), 17.0),
                ("R9", (7.0, 3.0, round(bottom)), 135.0)
            ]
        );
        assert_eq!(scene.models.len(), 1);
        assert_eq!(models.load(&scene.models[0].file).unwrap().bytes, STEP);

        // The manifest lists LOGO too, and coverage still finds each part.
        let listed = |index: usize| {
            let footprint = &manifest["footprints"][index];
            let field = |key: &str| footprint[key].clone();
            (field("reference"), field("side"), field("dnp"))
        };
        let placed: Vec<_> = (scene.coverage.models.iter())
            .map(|entry| listed(entry.footprint))
            .collect();
        assert_eq!(
            placed,
            [
                (json!("U1"), json!("front"), json!(false)),
                (json!("R9"), json!("back"), json!(false))
            ]
        );
        assert_eq!(listed(4), (json!("LOGO"), json!("back"), json!(true)));
        let thickness = manifest["board"]["thickness"].as_f64().unwrap();
        assert!((thickness - 1.2).abs() < 1e-9, "{thickness}");
    }

    #[test]
    fn parts_sharing_a_designator_keep_their_own_models() {
        let xml = file().0.replace(r#"refDes="R9""#, r#"refDes="U1""#);
        let IpcScene { scene, .. } = built(&xml);
        let sides: Vec<_> = (scene.components.iter())
            .map(|component| component.transform.transform_point3(DVec3::ZERO).z > 0.0)
            .collect();
        assert_eq!(sides, [true, false]);
    }

    #[test]
    fn the_body_is_cut_by_holes_through_the_board_alone() {
        let IpcScene { scene, .. } = built(&file().0);
        let [body] = solids(&scene, LayerKind::Body)[..] else {
            panic!("one body solid");
        };
        // The stackup's 1.2 mm less two default copper foils.
        assert!((body.z1 - body.z0 - 1.13).abs() < 1e-9);
        // The round cutout and the plated hole at (6, 2); not the blind
        // hole at (4, 6) or the vias.
        let holes: Vec<_> = (body.solid.holes.iter())
            .map(|hole| {
                let points: Vec<_> = hole.polyline(1e-3).iter().map(|v| v.point).collect();
                let (low, high) = points.iter().fold(
                    (DVec2::splat(f64::INFINITY), DVec2::splat(f64::NEG_INFINITY)),
                    |(low, high), &p| (low.min(p), high.max(p)),
                );
                ((low + high) / 2.0, high.x - low.x)
            })
            .collect();
        assert_eq!(holes.len(), 2, "{holes:?}");
        assert!(
            holes.iter().any(|(center, width)| {
                center.distance(DVec2::new(6.0, 2.0)) < 1e-3 && (width - 0.4).abs() < 1e-3
            }),
            "{holes:?}"
        );
        // The hole is a circle, not chords of one.
        let hole = (body.solid.holes.iter())
            .map(|hole| hole.polyline(1e-3))
            .find(|ring| ring[0].point.distance(DVec2::new(6.0, 2.0)) < 0.21)
            .unwrap();
        assert!(
            (hole.iter()).all(|v| v
                .center
                .is_some_and(|c| c.distance(DVec2::new(6.0, 2.0)) < 1e-9)),
            "{hole:?}"
        );
    }

    /// [`file`] with the layers `rows` name, and their thicknesses, as its stackup.
    fn with_stackup(rows: &[(&str, f64)]) -> String {
        let stackup = (rows.iter().enumerate())
            .map(|(sequence, (name, thickness))| {
                format!(
                    r#"<StackupLayer layerOrGroupRef="{name}" thickness="{thickness}" sequence="{sequence}"/>"#
                )
            })
            .collect::<String>();
        file()
            .0
            .replace(
                r#"<Stackup name="s" overallThickness="1.2" whereMeasured="MASK"/>"#,
                &format!(
                    r#"<Stackup name="s" overallThickness="1.2" whereMeasured="MASK"><StackupGroup name="g" thickness="1.2">{stackup}</StackupGroup></Stackup>"#
                ),
            )
            .replace(
                r#"<Layer name="IN1""#,
                r#"<Layer name="D1" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="D2" layerFunction="DIELCORE" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="COVER" layerFunction="DIELCOVERLAY" side="TOP" polarity="POSITIVE"/>
      <Layer name="IN1""#,
            )
    }

    #[test]
    fn the_manifest_lists_the_stackup_from_the_top_down() {
        let listed = |rows: &[(&str, f64)], missing: &str| -> Vec<String> {
            let xml = with_stackup(rows).replace(
                &format!(r#"<Layer name="{missing}" layerFunction="SIGNAL" side="{missing}""#),
                &format!(r#"<Layer name="{missing}" layerFunction="SIGNAL" side="INTERNAL""#),
            );
            let layers = &built(&xml).manifest["board"]["stackup"]["layers"];
            (layers.as_array().unwrap().iter())
                .map(|layer| layer["name"].as_str().unwrap().to_owned())
                .collect()
        };
        let (top, core, bottom) = (("TOP", 0.035), ("D1", 0.025), ("BOTTOM", 0.035));
        // Dielectrics can be on either side of a lone foil, and thicker outside it.
        let cover = ("COVER", 0.05);
        for (rows, missing) in [
            (&[cover, top, core][..], "BOTTOM"),
            (&[top, core, bottom][..], ""),
            (&[top, core][..], "BOTTOM"),
            (&[core, bottom][..], "TOP"),
        ] {
            let names: Vec<_> = rows.iter().map(|(name, _)| *name).collect();
            let reversed: Vec<_> = rows.iter().rev().copied().collect();
            assert_eq!(listed(rows, missing), names);
            assert_eq!(listed(&reversed, missing), names);
        }
    }

    #[test]
    fn the_core_is_what_the_stackup_lists_between_the_outer_foils() {
        let core = |rows: &[(&str, f64)]| {
            let IpcScene { scene, .. } = built(&with_stackup(rows));
            let [body] = solids(&scene, LayerKind::Body)[..] else {
                panic!("one body solid");
            };
            ((body.z1 - body.z0) * 1e6).round() / 1e6
        };
        let (top, bottom, inner) = (("TOP", 0.035), ("BOTTOM", 0.035), ("IN1", 0.02));
        // Not the 1.2 mm over the mask less the foils, 1.13 mm.
        let full = [("MASK", 0.02), top, ("D1", 0.5), inner, ("D2", 0.5), bottom];
        assert_eq!(core(&full), 1.02);
        // A stackup with no dielectric between two foils says too little:
        // the stated thickness is the better guess.
        assert_eq!(core(&[top, ("D1", 0.5), inner, bottom]), 1.13);
        // Internal copper cannot stand in for a missing bottom foil.
        assert_eq!(core(&[top, ("D1", 0.5), inner]), 1.13);
    }

    #[test]
    fn a_capped_via_seals_its_copper_and_a_bare_mask_side_is_left_out() {
        // The whole top is open to the mask.
        let xml = file().0.replace(
            r#"<LayerFeature layerRef="MASK">"#,
            r#"<LayerFeature layerRef="MASK">
          <Set><Features><Contour><Polygon><PolyBegin x="-1" y="-1"/><PolyStepSegment x="20" y="-1"/><PolyStepSegment x="20" y="20"/><PolyStepSegment x="-1" y="20"/><PolyStepSegment x="-1" y="-1"/></Polygon></Contour></Features></Set>"#,
        );
        let IpcScene { scene, .. } = built(&xml);
        let holes: Vec<DVec2> = (solids(&scene, LayerKind::Copper { layer: 0 }).iter())
            .flat_map(|prism| &prism.solid.holes)
            .map(|hole| {
                let ring = hole.polyline(1e-3);
                ring.iter().map(|v| v.point).sum::<DVec2>() / ring.len() as f64
            })
            .collect();
        let near = |x: f64| holes.iter().any(|c| c.distance(DVec2::new(x, 2.0)) < 0.05);
        assert!(near(2.2) && !near(1.8), "{holes:?}");
        let kinds: Vec<_> = scene.layers.iter().map(|layer| layer.kind).collect();
        assert!(
            !kinds.contains(&LayerKind::Soldermask { front: true }),
            "{kinds:?}"
        );
    }

    #[test]
    fn models_come_from_the_board_its_parts_do() {
        // The panel repeats an untyped board, without models, before the typed
        // one. Both have a U1; the untyped board's has no model to borrow.
        let xml = file().0.replace(
            r#"<StepRepeat stepRef="board""#,
            r#"<StepRepeat stepRef="other" x="1" y="1" nx="1" ny="1" dx="0" dy="0" angle="0" mirror="false"/>
        <StepRepeat stepRef="board""#,
        ).replace(
            r#"<Step name="panel" type="PALLET">"#,
            r#"<Step name="other">
        <Profile><Polygon><PolyBegin x="0" y="0"/><PolyStepSegment x="5" y="0"/><PolyStepSegment x="5" y="5"/><PolyStepSegment x="0" y="5"/><PolyStepSegment x="0" y="0"/></Polygon></Profile>
        <Component refDes="U1" packageRef="pkg-smt" part="part-u1" layerRef="TOP" mountType="SMT"><Location x="3" y="3"/></Component>
      </Step>
      <Step name="panel" type="PALLET">"#,
        );
        let IpcScene { scene, models, .. } = built(&xml);
        assert!(scene.components.is_empty());
        assert!(models.0.is_empty());
    }

    #[test]
    fn a_single_sided_board_has_no_bottom_copper_or_mask() {
        let xml = file().0.replace(
            r#"<Layer name="BOTTOM" layerFunction="SIGNAL" side="BOTTOM""#,
            r#"<Layer name="BOTTOM" layerFunction="SIGNAL" side="INTERNAL""#,
        );
        let IpcScene { scene, .. } = built(&xml);
        let kinds: Vec<_> = scene.layers.iter().map(|layer| layer.kind).collect();
        assert!(kinds.contains(&LayerKind::Copper { layer: 0 }), "{kinds:?}");
        assert!(
            !kinds.contains(&LayerKind::Copper { layer: 1 }),
            "{kinds:?}"
        );
        assert!(!kinds.contains(&LayerKind::Soldermask { front: false }));
    }

    #[test]
    fn exports_the_board_and_reports_a_model_the_file_does_not_embed() {
        let (xml, sha) = file();
        let mut step = Vec::new();
        let report = export(&xml, "board", Resolution::default(), &mut step).unwrap();
        let text = String::from_utf8_lossy(&step);
        assert!(report.coverage.is_complete(), "{:?}", report.warnings);
        for part in ["board_PCB", "board_copper", "board_soldermask", &sha] {
            assert!(text.contains(&format!("PRODUCT('{part}'")), "{part}");
        }

        let xml = xml.replacen(
            &format!(r#"name="diode.model.{sha}""#),
            r#"name="other""#,
            1,
        );
        let report = export(&xml, "board", Resolution::default(), &mut Vec::new()).unwrap();
        let missing: Vec<_> = (report.coverage.incomplete())
            .map(|model| (model.reference.as_str(), model.model.as_str()))
            .collect();
        assert_eq!(missing, [("U1", sha.as_str()), ("R9", sha.as_str())]);
    }
}
