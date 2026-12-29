//! An IPC-2581 board as a 3D [`Scene`]: the board body with the holes
//! through it, the outer copper, the solder mask and the legend in the
//! file's colours, and every fitted part with the STEP models
//! `pcb ipc embed-models` put in the file. [`export`] writes it as a STEP
//! assembly with pcb-step's writer.
//!
//! The scene is laid out as pcb-step lays out a KiCad board: millimetres in
//! the board step's frame, y up, the dielectric from z = 0 up and the outer
//! copper outside it, the mask and legend as faces just above the copper.
//! A `visual` scene, for a viewer, has what `pcb gltf export` draws of a KiCad
//! board: inner copper, plated barrels and paste too.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::hash::Hash;
use std::io::Write;

use anyhow::{Context, Result, bail};
use glam::{DVec2, DVec3};
use ipc2581::types::LayerFunction;
use ipc2581::{Ipc2581, Symbol};
use pcb_ir::dialects::artwork;
use pcb_ir::dialects::assembly::{Population, Scope};
use pcb_ir::dialects::ipc::analysis::board_step;
use pcb_ir::dialects::ipc::{
    ArtworkScope, ArtworkTarget, Design, Document, Feature, FeatureBucket, FeatureKind,
    FeatureSpan, LayerId, PlatingKind, ProfileSet, lower_layer_to_artwork_with, process,
    profile_occurrences_for,
};
use pcb_ir::dialects::placement::{PlacementMount, PlacementSide, lower_single_board};
use pcb_ir::dialects::{LayerRole, Side};
use pcb_ir::geom::dfm::BBoxIndex;
use pcb_ir::geom::{BBox, ContourSet, FillRule, Resolution, Span};
use pcb_ir::import::ipc2581::import_design;
use pcb_step::manifest::Aabb3;
use pcb_step::scene::{
    Component, DEFAULT_CORE_COLOR, Face, Layer, LayerKind, MASK_ABOVE_SURFACE, Model,
    PASTE_ABOVE_SURFACE, PASTE_RGB, PLATING, Prism, SILK_ABOVE_SURFACE, Scene, Shape, Solid,
    model_transform,
};
use pcb_step::{
    Coverage, LoadedModel, ModelCoverage, ModelError, ModelFile, ModelFormat, Report, Status,
};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::BoardSide;
use crate::accessors::{IpcAccessor, StackupDetails, StackupLayerInfo, StackupLayerType};
use crate::geometry::composite::{design_style, outer_copper};
use crate::layers::{ir_side, layer_role};
use crate::models::{component_model_refs, extract_step_models};

/// Copper a stackup leaves unsaid: one ounce.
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
    } = scene(xml, resolution, false)?;
    let mut report = Report::default();
    let load = |file: &ModelFile| models.load(file);
    pcb_step::export_scene(&mut scene, &load, name, sink, &mut report)?;
    Ok(report)
}

/// The board of `xml` as a scene. A `visual` one has everything
/// `pcb gltf export` draws of a KiCad board with its inner copper: copper and
/// pads by layer and net, plated barrels, paste, and the parts not fitted,
/// which the manifest marks. Otherwise it is the board's outside and its
/// fitted parts.
pub fn scene(xml: &str, resolution: Resolution, visual: bool) -> Result<IpcScene> {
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
        || layers(&ipc, &design, resolution, visual),
        || extract_step_models(xml, &step.name),
    );
    let BoardLayers {
        layers,
        surface,
        manifest: board,
        pads,
    } = layers?;
    let models = models?;

    let mut scene = empty_scene();
    scene.layers = layers;
    let mut footprints = Vec::new();
    let placements = lower_single_board(&assembly)?.components;
    // Pads name their part by designator, which says nothing where two share it.
    let mut uses = BTreeMap::<String, usize>::new();
    for placement in &placements {
        *uses.entry(placement.designator.clone()).or_default() += 1;
    }
    for (index, placement) in placements.into_iter().enumerate() {
        let pads = pads
            .get(&placement.designator)
            .filter(|_| uses[&placement.designator] == 1);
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
            "nets": pads.map_or(json!([]), |pads| json!(pads.nets)),
            "footprintBounds": pads.and_then(|pads| Some(pads.bounds?.to_json())),
            "models": [],
        }));
        if dnp && !visual {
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

/// Turn a stackup listed from the bottom up over. A file may list it from
/// either end, and the layers' sides say which: each pair of rows is in order,
/// out of order, or says nothing.
fn put_top_first(design: &Design, stackup: &mut StackupDetails) {
    let ranks: Vec<i32> = (stackup.layers.iter())
        .map(|layer| {
            let definition = (design.layer_id(&layer.name))
                .and_then(|id| design.layer_definition(id))
                .map(|layer| ir_side(layer.side));
            match definition {
                Some(Side::Top) => 0,
                Some(Side::Bottom) => 2,
                _ => 1,
            }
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
        stackup.layers.reverse();
    }
}

/// A copper layer the scene draws, and its bottom and top.
struct CopperLayer {
    /// `None` for a side without copper, which keeps its place.
    id: Option<LayerId>,
    z: (f64, f64),
}

/// The copper between the outer layers, top first, at the heights the
/// `stackup`, itself top first, gives over the core. Copper it gives no
/// thickness is an ounce, and the dielectrics it leaves unsaid share the rest
/// of the core. A stackup that leaves inner copper out does not say where it
/// is, so all of it is in the order the file defines it, evenly apart.
fn inner_copper(
    design: &Design,
    stackup: &StackupDetails,
    section: &BoardSection,
) -> Vec<CopperLayer> {
    let row = |side: usize| {
        let name = design.resolve(design.layer_definition(section.copper[side]?)?.name);
        stackup.layers.iter().position(|layer| layer.name == name)
    };
    let between = row(0).map_or(0, |i| i + 1)..row(1).unwrap_or(stackup.layers.len());
    let mut listed: Vec<(Option<LayerId>, Option<f64>)> = (stackup.layers.get(between))
        .unwrap_or_default()
        .iter()
        .filter_map(|layer| {
            let id = match layer.layer_type {
                StackupLayerType::Conductor => Some(design.layer_id(&layer.name)?),
                kind if kind.is_dielectric() => None,
                _ => return None,
            };
            Some((id, layer.thickness_mm.filter(|mm| *mm > 0.0)))
        })
        .collect();
    let find = |id: LayerId| listed.iter().find(|row| row.0 == Some(id));
    let declared: Vec<LayerId> = (design.copper_stack().into_iter())
        .filter_map(|name| design.layer_id(design.resolve(name)))
        .filter(|id| !section.copper.contains(&Some(*id)))
        // Other copper on an outer side is an inner layer only if listed as one.
        .filter(|id| {
            let side = design
                .layer_definition(*id)
                .map(|layer| ir_side(layer.side));
            find(*id).is_some() || !matches!(side, Some(Side::Top | Side::Bottom))
        })
        .collect();
    if declared.iter().any(|id| find(*id).is_none()) {
        listed = (declared.iter())
            .map(|id| (Some(*id), find(*id).and_then(|row| row.1)))
            .collect();
    }
    // Between any two copper layers is a dielectric, listed or not.
    let mut rows: Vec<(Option<LayerId>, Option<f64>)> = Vec::new();
    for row in listed {
        if row.0.is_some() && rows.last().is_none_or(|(id, _)| id.is_some()) {
            rows.push((None, None));
        }
        rows.push(row);
    }
    if rows.last().is_none_or(|(id, _)| id.is_some()) {
        rows.push((None, None));
    }
    let given = |(id, mm): &(Option<LayerId>, Option<f64>)| mm.or(id.map(|_| DEFAULT_COPPER_MM));
    let known: f64 = rows.iter().filter_map(given).sum();
    let unsaid = rows.iter().filter(|row| given(row).is_none()).count();
    let share = (section.core - known).max(0.0) / unsaid.max(1) as f64;
    let scale = section.core / (known + share * unsaid as f64);
    let mut z = section.core;
    (rows.iter())
        .filter_map(|row| {
            let top = z;
            z -= given(row).unwrap_or(share) * scale;
            Some(CopperLayer {
                id: Some(row.0?),
                z: (z, top),
            })
        })
        .collect()
}

/// The `board` of a scene's manifest. Its `copper` and `nets` are what the
/// scene draws; its stackup is the file's.
fn board_manifest(
    design: &Design,
    stackup: &StackupDetails,
    copper: &[CopperLayer],
    nets: &[&str],
) -> Value {
    // A side without copper keeps its place under KiCad's name for it.
    let name = |(index, layer): (usize, &CopperLayer)| {
        (layer.id.and_then(|id| design.layer_definition(id)))
            .map_or(["F.Cu", "B.Cu"][index.min(1)], |layer| {
                design.resolve(layer.name)
            })
    };
    let layers: Vec<Value> = (stackup.layers.iter())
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
    json!({
        "thickness": copper[0].z.1 - copper[copper.len() - 1].z.0,
        "copperLayers": copper.iter().enumerate().map(name).collect::<Vec<_>>(),
        "copperZ": copper.iter().map(|layer| layer.z).collect::<Vec<_>>(),
        "nets": nets,
        "stackup": (!layers.is_empty()).then(|| json!({
            "layers": layers,
            "copperFinish": stackup.surface_finish.as_ref().map(|finish| &finish.name),
        })),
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

struct BoardLayers {
    /// The body, copper, paste, legend and mask, in that order.
    layers: Vec<Layer>,
    /// The bottom and top the parts stand on.
    surface: (f64, f64),
    /// Its [`board_manifest`].
    manifest: Value,
    /// The pads of each part, by its designator.
    pads: BTreeMap<String, PartPads>,
}

/// What a copper region is of: whether pads, and their net.
type CopperOwner = (bool, Option<Symbol>);

fn layers(
    ipc: &Ipc2581,
    design: &Design,
    resolution: Resolution,
    visual: bool,
) -> Result<BoardLayers> {
    // Which stackup a board uses is a region association this does not read.
    if design.stackups.len() != 1 {
        bail!("IPC-2581 design must have exactly one stackup");
    }
    let accessor = IpcAccessor::new(ipc);
    let mut stackup = accessor
        .stackup_details()
        .context("IPC-2581 design has no stackup")?;
    let section = board_section(design, &stackup).context("IPC-2581 stackup has no thickness")?;
    put_top_first(design, &mut stackup);
    let (core, surface) = (section.core, section.surface);
    let outer = |side: usize, z| CopperLayer {
        id: section.copper[side],
        z,
    };
    let mut copper = vec![outer(0, (core, surface.1))];
    if visual {
        copper.extend(inner_copper(design, &stackup, &section));
    }
    copper.push(outer(1, (surface.0, 0.0)));
    let last = copper.len() - 1;
    let sides = [Side::Top, Side::Bottom];

    let profile =
        ContourSet::from_contours(&profile_contours(design), FillRule::EvenOdd, resolution)?;
    let holes = holes(design, &copper, resolution)?;
    let union_of = |cuts: &dyn Fn(&Hole) -> bool| {
        let regions = holes.iter().filter(|hole| cuts(hole));
        ContourSet::union_all(resolution, regions.map(|hole| hole.region.clone()))
    };
    // As KiCad's STEP export, vias stay in the body, or as its VRML export,
    // each that reaches a surface goes through it.
    let through = union_of(&|hole| match visual {
        true => hole.top == 0 || hole.bottom == last,
        false => hole.opens == [true, true] && !hole.is_via(),
    })?;
    // What is drilled out of each copper layer, and out of the mask and
    // legend on it.
    let drills = (0..copper.len())
        .into_par_iter()
        .map(|index| {
            union_of(&|hole| match visual {
                true => (hole.top..=hole.bottom).contains(&index),
                // A capped via's copper seals it.
                false => {
                    hole.opens[usize::from(index == last)] && hole.plating != PlatingKind::ViaCapped
                }
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let open = [&drills[0], &drills[last]];
    let image = |role: LayerRole, side: Side| {
        let images = layers_of(design, role, side)
            .map(|layer| design.composed_layer_image(layer, ArtworkScope::Board, resolution))
            .collect::<Result<Vec<_>>>()?;
        Ok::<_, anyhow::Error>(ContourSet::union_all(resolution, images)?)
    };
    let draw_copper = || {
        (copper.par_iter().zip(&drills))
            .map(|(layer, drills)| {
                let Some(id) = layer.id else {
                    return Ok(Vec::new());
                };
                if !visual {
                    let image = design.composed_layer_image(id, ArtworkScope::Board, resolution)?;
                    let region = image.intersection(&profile)?.difference(drills)?;
                    return Ok(vec![((false, None), Solid::of_region(&region))]);
                }
                let owned = owned_regions(design, id, resolution, &|_, feature| {
                    Some((is_pad(feature), feature.net))
                })?;
                // Pads stand on their own, so other copper is cut away under them.
                let pads = (owned.iter())
                    .filter(|((pad, _), _)| *pad)
                    .map(|(_, region)| region.clone());
                let around = Cutter::new(ContourSet::union_all(resolution, pads)?.union(drills)?);
                let drills = Cutter::new(drills.clone());
                (owned.into_par_iter())
                    .map(|(owner, region)| {
                        let cut = if owner.0 { &drills } else { &around };
                        let region = cut.cut(&region)?.intersection(&profile)?;
                        Ok((owner, Solid::of_region(&region)))
                    })
                    .collect()
            })
            .collect::<Result<Vec<Vec<(CopperOwner, Vec<Solid>)>>>>()
    };
    let draw_body = || anyhow::Ok(Solid::of_region(&profile.difference(&through)?));
    // The mask image is where the mask is open.
    let draw_mask = |index: usize| {
        let mask = image(LayerRole::Soldermask, sides[index])?;
        anyhow::Ok(profile.difference(&mask)?.difference(open[index])?)
    };
    let (solids, (body, masks)) = rayon::join(draw_copper, || {
        rayon::join(draw_body, || rayon::join(|| draw_mask(0), || draw_mask(1)))
    });
    let (mut solids, body, masks) = (solids?, body?, [masks.0?, masks.1?]);
    let nets: Vec<&str> = (solids.iter().flatten())
        .filter_map(|((_, net), _)| *net)
        .chain(holes.iter().filter_map(|hole| hole.net))
        .map(|net| design.resolve(net))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // One-based, zero for none.
    let net_id = |net: Option<Symbol>| {
        net.and_then(|net| nets.binary_search(&design.resolve(net)).ok())
            .map_or(0, |index| index as u32 + 1)
    };
    let manifest = board_manifest(design, &stackup, &copper, &nets);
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
            (body.into_iter())
                .map(|solid| prism(0.0, core, 0, solid))
                .collect(),
        ),
    }];
    let mut push_copper = |kind: LayerKind, index: usize, prisms: Vec<Prism>| {
        layers.push(Layer {
            kind,
            color: color(style[usize::from(index == last)].finish.color),
            transparency: None,
            shape: Shape::Solids(prisms),
        });
    };
    for pads in [false, true] {
        for (index, (layer, solids)) in copper.iter().zip(&mut solids).enumerate() {
            let (z0, z1) = layer.z;
            let prisms = (solids.iter_mut())
                .filter(|((pad, _), _)| *pad == pads)
                .flat_map(|((_, net), solids)| {
                    let net = net_id(*net);
                    (solids.drain(..)).map(move |solid| prism(z0, z1, net, solid))
                })
                .collect();
            let layer = index as u32;
            let kind = match pads {
                true => LayerKind::Pads { layer: Some(layer) },
                false => LayerKind::Copper { layer },
            };
            push_copper(kind, index, prisms);
        }
    }
    if visual {
        for (vias, kind) in [
            (false, LayerKind::Pads { layer: None }),
            (true, LayerKind::Vias),
        ] {
            let prisms = (holes.par_iter())
                .filter(|hole| hole.is_plated() && hole.is_via() == vias && hole.top < hole.bottom)
                .map(|hole| {
                    let bore = hole.region.disk_erode(PLATING)?;
                    if bore.is_empty() {
                        return Ok(Vec::new());
                    }
                    let (z0, z1) = (copper[hole.bottom].z.0, copper[hole.top].z.1);
                    let barrel = hole.region.difference(&bore)?.intersection(&profile)?;
                    Ok((Solid::of_region(&barrel).into_iter())
                        .map(|solid| prism(z0, z1, net_id(hole.net), solid))
                        .collect())
                })
                .collect::<Result<Vec<Vec<_>>>>()?;
            push_copper(kind, 0, prisms.into_iter().flatten().collect());
        }
    }
    let face = |side: Side, above: f64, region: &ContourSet| Shape::Faces {
        z: match side {
            Side::Top => surface.1 + above,
            _ => surface.0 - above,
        },
        up: side == Side::Top,
        faces: Face::of_region(region),
    };
    if visual {
        // A part not fitted can be hidden, but its paste could not.
        let unfitted: HashSet<Symbol> = design
            .component_occurrences(ArtworkScope::Board)?
            .iter()
            .filter(|occurrence| occurrence.population == Population::DoNotPopulate)
            .filter_map(|occurrence| {
                let component = design.component_definition(occurrence.id.component)?;
                component.source.ref_des
            })
            .collect();
        for side in sides {
            let printed = layers_of(design, LayerRole::Paste, side)
                .map(|layer| {
                    owned_regions(design, layer, resolution, &|doc, feature| {
                        let mut parts = parts_of(doc, feature).peekable();
                        let fitted =
                            parts.peek().is_none() || parts.any(|part| !unfitted.contains(&part));
                        fitted.then_some(())
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let paste = printed.into_iter().flatten().map(|(_, region)| region);
            layers.push(Layer {
                kind: LayerKind::Paste {
                    front: side == Side::Top,
                },
                color: PASTE_RGB,
                transparency: None,
                shape: face(
                    side,
                    PASTE_ABOVE_SURFACE,
                    &ContourSet::union_all(resolution, paste)?,
                ),
            });
        }
    }
    for (index, side) in sides.into_iter().enumerate() {
        let legend = image(LayerRole::Legend, side)?
            .intersection(&profile)?
            .difference(open[index])?;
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
        layers.push(Layer {
            kind: LayerKind::Soldermask {
                front: side == Side::Top,
            },
            color: color(style[index].mask.color),
            transparency: Some(MASK_TRANSPARENCY),
            shape: face(side, MASK_ABOVE_SURFACE, &masks[index]),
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
    Ok(BoardLayers {
        layers,
        surface,
        manifest,
        pads: part_pads(design, &copper)?,
    })
}

fn prism(z0: f64, z1: f64, net: u32, solid: Solid) -> Prism {
    Prism { z0, z1, net, solid }
}

/// A region of many small pieces to cut out of others. A net's bounds can be
/// most of the board, so what reaches it is looked up ring by ring.
struct Cutter {
    region: ContourSet,
    rings: BBoxIndex,
}

impl Cutter {
    fn new(region: ContourSet) -> Self {
        let bounds = region.bounded_rings().map(|(_, bounds)| bounds).collect();
        Self {
            region,
            rings: BBoxIndex::new(bounds),
        }
    }

    /// `region` without this one. A hole that is near keeps the ring around
    /// it, whose bounds contain its own.
    fn cut(&self, region: &ContourSet) -> Result<ContourSet> {
        let near: BTreeSet<usize> = (region.bounded_rings())
            .flat_map(|(_, bounds)| self.rings.query(bounds.expand(1e-3)))
            .collect();
        let rings = near.into_iter().map(|ring| self.region.ring(ring).to_vec());
        let near = ContourSet::from_regularized(
            rings.collect(),
            self.region.resolution,
            self.region.uncertainty_mm,
        );
        Ok(region.difference(&near)?)
    }
}

/// Whether a copper feature is a part's pad, and not a via's ring.
fn is_pad(feature: &Feature) -> bool {
    feature.kind == FeatureKind::Padstack && feature.bucket != FeatureBucket::Via
}

/// The parts a feature is a pad of: those its pins name and its set's.
fn parts_of<'a>(doc: &'a Document, feature: &Feature) -> impl Iterator<Item = Symbol> + 'a {
    let set = feature.set.map(|set| &doc.feature_sets[set as usize]);
    (feature.pin_refs.slice(&doc.pin_refs).iter())
        .filter_map(|pin| pin.component_ref)
        .chain(set.and_then(|set| set.component_ref))
}

/// The image of one layer of the board, split by what `owner` makes of its
/// features. One without an owner is left out.
fn owned_regions<Owner: Clone + Eq + Hash + Send>(
    design: &Design,
    layer: LayerId,
    resolution: Resolution,
    owner: &dyn Fn(&Document, &Feature) -> Option<Owner>,
) -> Result<Vec<(Owner, ContourSet)>> {
    let mut doc = design.materialize_layer(layer, ArtworkScope::Board)?;
    process::normalize_for_artwork(&mut doc, resolution)?;
    let source = &doc.layers[0];
    let header = artwork::Layer {
        name: source.name.clone(),
        role: layer_role(source.layer_function),
        side: Side::None,
        objects: Span::EMPTY,
        bbox: source.bbox,
        meta: (),
    };
    let target = ArtworkTarget::default();
    let artwork = lower_layer_to_artwork_with(&doc, 0, header, &target, owner);
    let (mut layers, _) = artwork::compose_owner_regions(&artwork, Option::clone, resolution)?;
    Ok(layers.pop().unwrap_or_default())
}

/// The pads of a part, on every copper layer the scene draws.
#[derive(Default)]
struct PartPads {
    bounds: Option<Aabb3>,
    nets: BTreeSet<String>,
}

fn part_pads(design: &Design, copper: &[CopperLayer]) -> Result<BTreeMap<String, PartPads>> {
    let mut parts = BTreeMap::<String, PartPads>::new();
    for layer in copper {
        let Some(id) = layer.id else { continue };
        for occurrence in design.feature_occurrences(id, ArtworkScope::Board)? {
            let Some(feature) = (design.feature_definition(occurrence.id.feature))
                .filter(|feature| feature.kind == FeatureKind::Padstack)
            else {
                continue;
            };
            let BBox { min, max } = feature.bbox.transformed(occurrence.root_from_local);
            let bounds = Aabb3 {
                min: [min.x, min.y, layer.z.0],
                max: [max.x, max.y, layer.z.1],
            };
            for part in parts_of(&design.geometry, feature) {
                let pads = parts.entry(design.resolve(part).to_owned()).or_default();
                pads.bounds = Aabb3::union(pads.bounds, Some(bounds));
                (pads.nets).extend(feature.net.map(|net| design.resolve(net).to_owned()));
            }
        }
    }
    Ok(parts)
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

/// A hole or slot of the board.
struct Hole {
    region: ContourSet,
    plating: PlatingKind,
    net: Option<Symbol>,
    /// Whether it opens onto the top and the bottom.
    opens: [bool; 2],
    /// The first and last copper layer it goes through, of those the scene
    /// draws.
    top: usize,
    bottom: usize,
}

impl Hole {
    fn is_via(&self) -> bool {
        matches!(self.plating, PlatingKind::Via | PlatingKind::ViaCapped)
    }

    fn is_plated(&self) -> bool {
        self.is_via() || self.plating == PlatingKind::Plated
    }
}

fn holes(design: &Design, copper: &[CopperLayer], resolution: Resolution) -> Result<Vec<Hole>> {
    let outer = outer_copper(design)?;
    let last = copper.len() - 1;
    // A layer the scene does not draw may still say which side it is on.
    let position = |name: Symbol| {
        let id = design.layer_id(design.resolve(name))?;
        let drawn = copper.iter().position(|layer| layer.id == Some(id));
        drawn.or_else(|| match ir_side(design.layer_definition(id)?.side) {
            Side::Top => Some(0),
            Side::Bottom => Some(last),
            _ => None,
        })
    };
    let mut holes = Vec::new();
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
            let span = feature.intent.span;
            // An end the file leaves out is the outer copper on its side. A
            // span that names no copper drawn may go through all of it.
            let ends = match span {
                FeatureSpan::FromTo { from, to } => from
                    .map_or(Some(0), position)
                    .zip(to.map_or(Some(last), position)),
                FeatureSpan::Layer(name) => position(name).map(|at| (at, at)),
                FeatureSpan::ThroughBoard | FeatureSpan::Unknown => None,
            };
            let (from, to) = ends.unwrap_or((0, last));
            holes.push(Hole {
                region: design.feature_region(occurrence, resolution)?,
                plating: feature.intent.plating,
                net: feature.net,
                opens: outer
                    .map(|surface| design.span_opens_onto(span, surface, outer).unwrap_or(true)),
                top: from.min(to),
                bottom: from.max(to),
            });
        }
    }
    Ok(holes)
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
        scene(xml, Resolution::default(), false).unwrap()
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

    #[test]
    fn a_visual_scene_puts_inner_copper_where_the_stackup_does() {
        let heights = |xml: &str| -> Value {
            let IpcScene { manifest, .. } = scene(xml, Resolution::default(), true).unwrap();
            let board = &manifest["board"];
            assert_eq!(board["copperLayers"], json!(["TOP", "IN1", "BOTTOM"]));
            let round = |z: &Value| (z.as_f64().unwrap() * 1e6).round() / 1e6;
            json!([
                round(&board["copperZ"][1][0]),
                round(&board["copperZ"][1][1])
            ])
        };
        let (top, bottom) = (("TOP", 0.035), ("BOTTOM", 0.035));
        for (rows, inner) in [
            (
                &[top, ("D1", 0.2), ("IN1", 0.02), ("D2", 0.8), bottom][..],
                [0.8, 0.82],
            ),
            // Copper without a thickness is a foil, not a share of the core.
            (
                &[top, ("D1", 0.2), ("IN1", 0.0), ("D2", 0.0), bottom],
                [0.895, 0.93],
            ),
            // The dielectric the file leaves out is still there.
            (&[top, ("D1", 0.5), ("IN1", 0.02), bottom], [0.61, 0.63]),
            // The file may not list the inner copper at all.
            (&[top, ("D1", 1.0), bottom], [0.4825, 0.5175]),
        ] {
            let reversed: Vec<_> = rows.iter().rev().copied().collect();
            assert_eq!(heights(&with_stackup(rows)), json!(inner), "{rows:?}");
            assert_eq!(heights(&with_stackup(&reversed)), json!(inner), "{rows:?}");
        }
        let blind_end = |xml: &str| -> f64 {
            let IpcScene { scene, .. } = scene(xml, Resolution::default(), true).unwrap();
            (solids(&scene, LayerKind::Pads { layer: None }).into_iter())
                .map(|barrel| barrel.z0)
                .reduce(f64::max)
                .unwrap()
        };
        // A second copper layer on top, which the stackup does not list, is not
        // an inner one, and a hole from it is from the top.
        let rows = [top, ("D1", 0.2), ("IN1", 0.02), ("D2", 0.8), bottom];
        let xml = with_stackup(&rows).replace(
            r#"<Layer name="IN1""#,
            r#"<Layer name="AUX" layerFunction="SIGNAL" side="TOP" polarity="POSITIVE"/>
      <Layer name="IN1""#,
        );
        assert_eq!(heights(&xml), json!([0.8, 0.82]));
        let from_aux = xml.replace(
            r#"<Span fromLayer="TOP" toLayer="IN1"/>"#,
            r#"<Span fromLayer="AUX" toLayer="IN1"/>"#,
        );
        assert_ne!(from_aux, xml);
        assert!((blind_end(&from_aux) - 0.8).abs() < 1e-9);
        // The file may not list any layer.
        assert_eq!(heights(&file().0), json!([0.5475, 0.5825]));

        // One that leaves a layer out does not say where it is, but the board
        // still has it, and holes still end there.
        let xml = with_stackup(&rows)
            .replace(
                r#"<Layer name="BLIND""#,
                r#"<Layer name="IN2" layerFunction="SIGNAL" side="INTERNAL" polarity="POSITIVE"/>
      <Layer name="BLIND""#,
            )
            .replace(r#"toLayer="IN1""#, r#"toLayer="IN2""#);
        let IpcScene { manifest, .. } = scene(&xml, Resolution::default(), true).unwrap();
        assert_eq!(
            manifest["board"]["copperLayers"],
            json!(["TOP", "IN1", "IN2", "BOTTOM"])
        );
        let gap = (1.02 - 0.02 - 0.035) / 3.0;
        let bottoms = [2.0 * gap + 0.035, gap];
        for (index, bottom) in bottoms.into_iter().enumerate() {
            let z = &manifest["board"]["copperZ"][index + 1][0];
            assert!((z.as_f64().unwrap() - bottom).abs() < 1e-9, "{z}");
        }
        assert!((blind_end(&xml) - gap).abs() < 1e-9);
    }

    #[test]
    fn a_visual_scene_has_inner_copper_barrels_nets_and_paste() {
        let rows = [
            ("TOP", 0.035),
            ("D1", 0.2),
            ("IN1", 0.02),
            ("D2", 0.8),
            ("BOTTOM", 0.035),
        ];
        // A plane on IN1 under every hole, and nets for it, a via and U1's pad.
        let xml = with_stackup(&rows)
            .replace(
                r#"<LayerFeature layerRef="BLIND">"#,
                r#"<LayerFeature layerRef="IN1">
          <Set net="GND"><Features><Contour><Polygon><PolyBegin x="1" y="1"/><PolyStepSegment x="7" y="1"/><PolyStepSegment x="7" y="7"/><PolyStepSegment x="1" y="7"/><PolyStepSegment x="1" y="1"/></Polygon></Contour></Features></Set>
        </LayerFeature>
        <LayerFeature layerRef="BLIND">"#,
            )
            .replace(
                r#"<Set geometry="via-padstack"><Hole name="standalone-via""#,
                r#"<Set geometry="via-padstack" net="GND"><Hole name="standalone-via""#,
            )
            .replacen(
                r#"<Set><Pad padstackDefRef="smt-padstack"><Location x="2" y="2"/>"#,
                r#"<Set net="VCC"><Pad padstackDefRef="smt-padstack"><Location x="2" y="2"/>"#,
                1,
            );
        let IpcScene {
            scene: board,
            manifest,
            ..
        } = scene(&xml, Resolution::default(), true).unwrap();
        // Where each solid is, its net and how many holes it has.
        let drawn = |kind: LayerKind| {
            let round = |v: f64| (v * 1e3).round() / 1e3;
            let mut drawn: Vec<_> = (solids(&board, kind).iter())
                .map(|prism| {
                    let points: Vec<_> = (prism.solid.outer.polyline(1e-3).iter())
                        .map(|v| v.point)
                        .collect();
                    let low = points.iter().copied().reduce(DVec2::min).unwrap();
                    let high = points.iter().copied().reduce(DVec2::max).unwrap();
                    let at = (low + high) / 2.0;
                    (
                        [round(at.x), round(at.y)],
                        [round(prism.z0), round(prism.z1)],
                        prism.net,
                        prism.solid.holes.len(),
                    )
                })
                .collect();
            drawn.sort_by(|a, b| a.partial_cmp(b).unwrap());
            drawn
        };
        assert_eq!(manifest["board"]["nets"], json!(["GND", "VCC"]));
        let nets = |index: usize| &manifest["footprints"][index]["nets"];
        assert_eq!([nets(0), nets(4)], [&json!(["VCC"]), &json!([])]);

        let (through, top) = ([-0.035, 1.055], [1.02, 1.055]);
        assert_eq!(
            drawn(LayerKind::Copper { layer: 1 }),
            [([4.0, 4.0], [0.8, 0.82], 1, 4)]
        );
        // The vias at x = 1.8 and 2.2 are in U1's pad, which is drawn alone.
        assert_eq!(
            drawn(LayerKind::Copper { layer: 0 }),
            [([8.0, 5.0], top, 0, 1)]
        );
        assert_eq!(
            drawn(LayerKind::Pads { layer: Some(0) }),
            [
                ([2.0, 2.0], top, 2, 2),
                ([4.0, 2.0], top, 0, 0),
                ([6.0, 2.0], top, 0, 1)
            ]
        );
        assert_eq!(
            drawn(LayerKind::Vias),
            [
                ([1.8, 2.0], through, 0, 1),
                ([2.2, 2.0], through, 0, 1),
                ([8.0, 5.0], through, 1, 1)
            ]
        );
        // The blind hole ends at IN1.
        assert_eq!(
            drawn(LayerKind::Pads { layer: None }),
            [
                ([4.0, 6.0], [0.8, 1.055], 0, 1),
                ([6.0, 2.0], through, 0, 1)
            ]
        );

        // A part that is not fitted keeps its model but not its paste.
        let pasted = |scene: &Scene| -> usize {
            (scene.layers.iter())
                .filter(|layer| layer.kind == LayerKind::Paste { front: true })
                .map(|layer| match &layer.shape {
                    Shape::Faces { faces, .. } => faces.len(),
                    Shape::Solids(_) => panic!("paste is flat"),
                })
                .sum()
        };
        let references = |scene: &Scene| -> Vec<String> {
            (scene.components.iter())
                .map(|component| component.reference.clone())
                .collect()
        };
        assert_eq!(pasted(&board), 1);
        assert_eq!(references(&board), ["U1", "R9", "LOGO"]);
        let unfitted = xml.replace(
            r#"<RefDes name="U1" packageRef="pkg-smt" populate="true""#,
            r#"<RefDes name="U1" packageRef="pkg-smt" populate="false""#,
        );
        // The paste's pin may name the part, or its set alone.
        let pin = r#"<Set><Pad padstackDefRef="smt-padstack"><Location x="2" y="2"/><StandardPrimitiveRef id="paste"/><PinRef componentRef="U1" pin="1"/>"#;
        let set = r#"<Set componentRef="U1"><Pad padstackDefRef="smt-padstack"><Location x="2" y="2"/><StandardPrimitiveRef id="paste"/>"#;
        assert!(unfitted.contains(pin));
        for xml in [unfitted.replace(pin, set), unfitted] {
            let IpcScene { scene: board, .. } = scene(&xml, Resolution::default(), true).unwrap();
            assert_eq!(pasted(&board), 0);
            assert_eq!(references(&board), ["U1", "R9", "LOGO"]);
        }
    }
}
