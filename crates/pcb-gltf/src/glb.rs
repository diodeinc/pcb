//! glTF 2.0 binary container, written small and cheap to draw: one mesh for
//! the board with a primitive per layer, and one mesh per distinct model
//! with a primitive per material, drawn once for all its footprints with
//! `EXT_mesh_gpu_instancing`. Positions are snapped to a 16-bit grid per mesh
//! and normals to 8 bits (`KHR_mesh_quantization`), and every vertex and index
//! buffer is compressed with `EXT_meshopt_compression`. A root node converts
//! the millimetre, z-up scene to glTF's metres, y up.

use std::collections::HashMap;
use std::f64::consts::FRAC_PI_2;
use std::io::Write;

use anyhow::{Result, ensure};
use glam::{DMat4, DVec3};
use meshopt_rs::index::IndexEncodingVersion;
use meshopt_rs::index::buffer::{encode_index_buffer, encode_index_buffer_bound};
use meshopt_rs::vertex::VertexEncodingVersion;
use meshopt_rs::vertex::buffer::{encode_vertex_buffer, encode_vertex_buffer_bound};
use meshopt_rs::vertex::filter::encode_filter_oct_8;
use pcb_step::manifest::{Aabb3, Bounds2, GeometryBounds, ZRange};
use pcb_step::scene::{Layer, LayerKind, Scene};
use pcb_step::{Board, Options, OutlinePolicy};
use rayon::prelude::*;
use serde_json::{Value, json};

use crate::mesh::Primitive;
use crate::models::{ModelMaterial, Models};

const ARRAY_BUFFER: u32 = 34962;
const ELEMENT_ARRAY_BUFFER: u32 = 34963;
const BYTE: u32 = 5120;
const FLOAT: u32 = 5126;
const UNSIGNED_SHORT: u32 = 5123;
const UNSIGNED_INT: u32 = 5125;

const QUANTIZATION: &str = "KHR_mesh_quantization";
const MESHOPT: &str = "EXT_meshopt_compression";
const INSTANCING: &str = "EXT_mesh_gpu_instancing";
const SPECULAR: &str = "KHR_materials_specular";

#[derive(Clone, Copy, PartialEq)]
struct Material {
    /// Linear RGBA.
    color: [f32; 4],
    metallic: f32,
    roughness: f32,
    double_sided: bool,
    specular: Option<([f32; 3], f32)>,
}

impl Material {
    fn json(&self) -> Value {
        let mut material = json!({
            "pbrMetallicRoughness": {
                "baseColorFactor": self.color,
                "metallicFactor": self.metallic,
                "roughnessFactor": self.roughness,
            },
        });
        if self.color[3] < 1.0 {
            material["alphaMode"] = json!("BLEND");
        }
        if self.double_sided {
            material["doubleSided"] = json!(true);
        }
        if let Some((color, strength)) = self.specular {
            material["extensions"] = json!({ SPECULAR: {
                "specularColorFactor": color,
                "specularFactor": strength,
            }});
        }
        material
    }
}

/// Board materials: KiCad's layer colours read as sRGB, as its VRML export
/// reads them. Exposed copper, pads included, takes the finish colour
/// `copper`, as in KiCad's VRML export; STEP keeps KiCad's STEP colours.
fn layer_material(layer: &Layer, copper: [f64; 3]) -> Material {
    let (metallic, roughness) = match layer.kind {
        LayerKind::Body => (0.0, 0.8),
        // Not metallic: without an environment map, metal renders black.
        LayerKind::Copper { .. } | LayerKind::Pads { .. } | LayerKind::Vias => (0.0, 0.4),
        LayerKind::Silkscreen { .. } => (0.0, 0.9),
        LayerKind::Soldermask { .. } => (0.0, 0.4),
        LayerKind::Paste { .. } => (0.0, 0.7),
    };
    let srgb = if layer.kind.is_copper() {
        copper
    } else {
        layer.color
    };
    let [r, g, b] = srgb.map(|c| srgb_to_linear(c as f32));
    Material {
        // Opaque silkscreen, as in KiCad's VRML export.
        color: [
            r,
            g,
            b,
            match layer.kind {
                LayerKind::Silkscreen { .. } => 1.0,
                _ => 1.0 - layer.transparency.unwrap_or(0.0) as f32,
            },
        ],
        metallic,
        roughness,
        double_sided: false,
        specular: None,
    }
}

/// Model colours use the exporter's sRGB convention. Models may have open
/// shells, so both sides are drawn.
fn model_material(model: ModelMaterial) -> Material {
    let [r, g, b, a] = model.color;
    let surface = model.surface;
    let [r, g, b] = [r, g, b].map(|c| srgb_to_linear(c) * surface.diffuse_strength.unwrap_or(1.0));
    let specular =
        (surface.specular_color.is_some() || surface.specular_strength.is_some()).then(|| {
            (
                // The extension multiplies by dielectric F0=0.04. Its color
                // factor may exceed 1; strength must remain in [0, 1].
                surface
                    .specular_color
                    .unwrap_or([1.0; 3])
                    .map(|c| srgb_to_linear(c) / 0.04),
                surface.specular_strength.unwrap_or(1.0),
            )
        });
    Material {
        color: [r, g, b, a],
        metallic: 0.0,
        // Approximate Phong n with Blinn exponent 4n, then map the NDF
        // parameter to glTF perceptual roughness (alpha = roughness²).
        roughness: surface
            .shininess
            .map(|n| (2.0 / (4.0 * f64::from(n) + 2.0)).powf(0.25) as f32)
            .unwrap_or(0.5),
        double_sided: true,
        specular,
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// The 16-bit grid a mesh's positions are snapped to: a position is
/// `origin + q * step`. A model's step is uniform so instance transforms
/// can absorb it; the board's vertical step is its own, or a wide board
/// would merge mask and copper.
#[derive(Clone, Copy)]
struct Grid {
    origin: DVec3,
    step: DVec3,
}

impl Grid {
    fn bounds<'a>(primitives: impl IntoIterator<Item = &'a Primitive>) -> (DVec3, DVec3) {
        let (mut lo, mut hi) = (DVec3::INFINITY, DVec3::NEG_INFINITY);
        for p in primitives.into_iter().flat_map(|p| &p.positions) {
            let p = DVec3::from(p.map(f64::from));
            lo = lo.min(p);
            hi = hi.max(p);
        }
        (lo, hi)
    }

    fn of<'a>(primitives: impl IntoIterator<Item = &'a Primitive>) -> Self {
        let (lo, hi) = Self::bounds(primitives);
        let extent = (hi - lo).max_element();
        Grid {
            origin: lo,
            step: DVec3::splat(if extent > 0.0 { extent / 65535.0 } else { 1.0 }),
        }
    }

    fn of_board<'a>(primitives: impl IntoIterator<Item = &'a Primitive>) -> Self {
        let (lo, hi) = Self::bounds(primitives);
        let d = hi - lo;
        let step = |extent: f64| if extent > 0.0 { extent / 65535.0 } else { 1.0 };
        let xy = step(d.x.max(d.y));
        Grid {
            origin: lo,
            step: DVec3::new(xy, xy, step(d.z)),
        }
    }

    /// Grid units to millimetres.
    fn matrix(&self) -> DMat4 {
        DMat4::from_translation(self.origin) * DMat4::from_scale(self.step)
    }
}

/// Encoded per-vertex `_NET_ID` attribute buffer, always 4-byte strided for
/// `EXT_meshopt_compression` `ATTRIBUTES` mode.
enum EncodedNetIds {
    /// `UNSIGNED_SHORT` (glTF 2.0 compliant for boards with <= 65535 nets).
    U16(Vec<u8>),
    /// `UNSIGNED_INT` fallback when any net id exceeds `u16::MAX`.
    U32(Vec<u8>),
}

/// A primitive's buffers, quantized and compressed.
struct Encoded {
    vertices: usize,
    positions: Vec<u8>,
    /// Grid bounds of the positions.
    bounds: [[u16; 3]; 2],
    normals: Option<Vec<u8>>,
    net_ids: Option<EncodedNetIds>,
    indices: Vec<u8>,
    index_count: usize,
}

fn encode_net_ids(net_ids: &[u32]) -> EncodedNetIds {
    let max_net = net_ids.iter().copied().max().unwrap_or(0);
    if max_net <= u16::MAX as u32 {
        let packed: Vec<[u8; 4]> = net_ids
            .iter()
            .map(|&n| {
                let [lo, hi] = (n as u16).to_le_bytes();
                [lo, hi, 0, 0]
            })
            .collect();
        EncodedNetIds::U16(encode_vertices(&packed))
    } else {
        let packed: Vec<[u8; 4]> = net_ids.iter().map(|&n| n.to_le_bytes()).collect();
        EncodedNetIds::U32(encode_vertices(&packed))
    }
}

/// Encode `primitive`, with its normals unless it is flat: loaders shade a
/// primitive without normals flat, which is exact for planar faces.
fn encode(primitive: &Primitive, grid: Grid, flat: bool) -> Encoded {
    let positions: Vec<[u16; 4]> = primitive
        .positions
        .iter()
        .map(|p| {
            let q = ((DVec3::from(p.map(f64::from)) - grid.origin) / grid.step)
                .round()
                .clamp(DVec3::ZERO, DVec3::splat(65535.0));
            [q.x as u16, q.y as u16, q.z as u16, 0]
        })
        .collect();
    let mut bounds = [[u16::MAX; 3], [0; 3]];
    for q in &positions {
        for k in 0..3 {
            bounds[0][k] = bounds[0][k].min(q[k]);
            bounds[1][k] = bounds[1][k].max(q[k]);
        }
    }
    // Normals take the octahedral filter: two 8-bit components that the
    // decoder expands back to a unit vector, which compress better than
    // three independent ones.
    let normals = (!flat).then(|| {
        let unit: Vec<[f32; 4]> = primitive
            .normals
            .iter()
            .map(|&[x, y, z]| {
                // Loaders apply the inverse of the node's (uneven) scale.
                let n = DVec3::new(x as f64, y as f64, z as f64) * grid.step;
                let n = (n / grid.step.max_element()).normalize_or_zero().as_vec3();
                [n.x, n.y, n.z, 0.0]
            })
            .collect();
        let mut normals = vec![[0u8; 4]; unit.len()];
        encode_filter_oct_8(normals.iter_mut(), 8, unit.iter());
        encode_vertices(&normals)
    });
    let net_ids = (!primitive.net_ids.is_empty()).then(|| {
        debug_assert_eq!(primitive.net_ids.len(), primitive.positions.len());
        encode_net_ids(&primitive.net_ids)
    });
    let mut indices = vec![0; encode_index_buffer_bound(primitive.indices.len(), positions.len())];
    let size = encode_index_buffer(&mut indices, &primitive.indices, IndexEncodingVersion::V1)
        .expect("buffer is at the bound");
    indices.truncate(size);
    Encoded {
        vertices: positions.len(),
        positions: encode_vertices(&positions),
        bounds,
        normals,
        net_ids,
        indices,
        index_count: primitive.indices.len(),
    }
}

fn encode_vertices<V>(vertices: &[V]) -> Vec<u8> {
    let mut out = vec![0; encode_vertex_buffer_bound(vertices.len(), size_of::<V>())];
    let size = encode_vertex_buffer(&mut out, vertices, VertexEncodingVersion::V0)
        .expect("buffer is at the bound");
    out.truncate(size);
    out
}

#[derive(Default)]
struct Gltf {
    /// The GLB's binary chunk: compressed buffers and instance data.
    bin: Vec<u8>,
    /// Size of the buffer the compressed views decode into.
    decoded: usize,
    views: Vec<Value>,
    accessors: Vec<Value>,
    materials: Vec<Material>,
}

impl Gltf {
    fn push_bin(&mut self, bytes: &[u8]) -> usize {
        let offset = self.bin.len();
        self.bin.extend_from_slice(bytes);
        self.bin.resize(self.bin.len().next_multiple_of(4), 0);
        offset
    }

    /// A view that decodes `data` into `count` elements of `stride` bytes.
    fn compressed_view(
        &mut self,
        data: &[u8],
        stride: usize,
        count: usize,
        mode: &str,
        filter: Option<&str>,
        target: u32,
    ) -> usize {
        let offset = self.push_bin(data);
        let length = stride * count;
        let mut view = json!({
            "buffer": 1,
            "byteOffset": self.decoded,
            "byteLength": length,
            "target": target,
            "extensions": { MESHOPT: {
                "buffer": 0,
                "byteOffset": offset,
                "byteLength": data.len(),
                "byteStride": stride,
                "count": count,
                "mode": mode,
            }},
        });
        if mode == "ATTRIBUTES" {
            view["byteStride"] = json!(stride);
        }
        if let Some(filter) = filter {
            view["extensions"][MESHOPT]["filter"] = json!(filter);
        }
        self.decoded = (self.decoded + length).next_multiple_of(4);
        self.views.push(view);
        self.views.len() - 1
    }

    fn accessor(&mut self, accessor: Value) -> usize {
        self.accessors.push(accessor);
        self.accessors.len() - 1
    }

    /// Instance data, uncompressed.
    fn floats<const N: usize>(&mut self, values: &[[f32; N]], kind: &str) -> usize {
        let bytes: Vec<u8> = values
            .iter()
            .flatten()
            .flat_map(|v| v.to_le_bytes())
            .collect();
        let offset = self.push_bin(&bytes);
        self.views
            .push(json!({ "buffer": 0, "byteOffset": offset, "byteLength": bytes.len() }));
        let view = self.views.len() - 1;
        self.accessor(json!({
            "bufferView": view,
            "componentType": FLOAT,
            "count": values.len(),
            "type": kind,
        }))
    }

    fn primitive(&mut self, encoded: &Encoded, material: Material) -> Value {
        let view = self.compressed_view(
            &encoded.positions,
            8,
            encoded.vertices,
            "ATTRIBUTES",
            None,
            ARRAY_BUFFER,
        );
        let position = self.accessor(json!({
            "bufferView": view,
            "componentType": UNSIGNED_SHORT,
            "count": encoded.vertices,
            "type": "VEC3",
            "min": encoded.bounds[0],
            "max": encoded.bounds[1],
        }));
        let mut attributes = json!({ "POSITION": position });
        if let Some(normals) = &encoded.normals {
            let view = self.compressed_view(
                normals,
                4,
                encoded.vertices,
                "ATTRIBUTES",
                Some("OCTAHEDRAL"),
                ARRAY_BUFFER,
            );
            attributes["NORMAL"] = json!(self.accessor(json!({
                "bufferView": view,
                "componentType": BYTE,
                "normalized": true,
                "count": encoded.vertices,
                "type": "VEC3",
            })));
        }
        if let Some(net_ids) = &encoded.net_ids {
            let (data, component) = match net_ids {
                EncodedNetIds::U16(data) => (data.as_slice(), UNSIGNED_SHORT),
                EncodedNetIds::U32(data) => (data.as_slice(), UNSIGNED_INT),
            };
            let view =
                self.compressed_view(data, 4, encoded.vertices, "ATTRIBUTES", None, ARRAY_BUFFER);
            attributes["_NET_ID"] = json!(self.accessor(json!({
                "bufferView": view,
                "componentType": component,
                "count": encoded.vertices,
                "type": "SCALAR",
            })));
        }
        // The largest index value is reserved for primitive restart.
        let (stride, component) = if encoded.vertices <= u16::MAX as usize {
            (2, UNSIGNED_SHORT)
        } else {
            (4, UNSIGNED_INT)
        };
        let view = self.compressed_view(
            &encoded.indices,
            stride,
            encoded.index_count,
            "TRIANGLES",
            None,
            ELEMENT_ARRAY_BUFFER,
        );
        let indices = self.accessor(json!({
            "bufferView": view,
            "componentType": component,
            "count": encoded.index_count,
            "type": "SCALAR",
        }));
        let material = match self.materials.iter().position(|m| *m == material) {
            Some(i) => i,
            None => {
                self.materials.push(material);
                self.materials.len() - 1
            }
        };
        json!({
            "attributes": attributes,
            "indices": indices,
            "material": material,
        })
    }
}

fn matrix(m: DMat4) -> Value {
    json!(m.to_cols_array())
}

const PROXY_COLOR: [f32; 4] = [0.85, 0.35, 0.2, 0.6];

pub(crate) fn write(
    board: &Board,
    options: &Options,
    scene: &Scene,
    layers: &[Primitive],
    models: &Models,
    sink: &mut dyn Write,
) -> Result<()> {
    let name = options.name.as_str();
    let copper = board.copper_color();
    let board_layers: Vec<(&Layer, &Primitive)> = scene
        .layers
        .iter()
        .zip(layers)
        .filter(|(_, primitive)| !primitive.is_empty())
        .collect();
    let board_grid = Grid::of_board(board_layers.iter().map(|(_, p)| *p));
    let model_grids: Vec<Grid> = models
        .meshes
        .iter()
        .map(|mesh| Grid::of(mesh.primitives.iter().map(|(_, p)| p)))
        .collect();

    // Quantize and compress every primitive in parallel. Every board layer
    // but the body is flat.
    let (board_encoded, model_encoded): (Vec<Encoded>, Vec<Vec<Encoded>>) = rayon::join(
        || {
            board_layers
                .par_iter()
                .map(|(layer, p)| encode(p, board_grid, layer.kind != LayerKind::Body))
                .collect()
        },
        || {
            models
                .meshes
                .par_iter()
                .zip(&model_grids)
                .map(|(mesh, grid)| {
                    mesh.primitives
                        .par_iter()
                        .map(|(_, p)| encode(p, *grid, false))
                        .collect()
                })
                .collect()
        },
    );

    let mut gltf = Gltf::default();
    let mut meshes = Vec::new();
    let mut nodes = vec![Value::Null];
    let mut children = Vec::new();

    if !board_layers.is_empty() {
        let copper_layers = board.copper_layers();
        let primitives: Vec<Value> = board_layers
            .iter()
            .zip(&board_encoded)
            .map(|((layer, _), encoded)| {
                let mut primitive = gltf.primitive(encoded, layer_material(layer, copper));
                primitive["extras"] = layer_extras(layer, copper_layers);
                primitive
            })
            .collect();
        meshes.push(json!({ "name": format!("{name}_PCB"), "primitives": primitives }));
        nodes.push(json!({ "name": "PCB", "mesh": 0, "matrix": matrix(board_grid.matrix()) }));
        children.push(nodes.len() - 1);
    }

    struct Placement<'a> {
        reference: &'a str,
        coverage: Option<usize>,
        matrix: DMat4,
    }
    let mut instances: Vec<Vec<Placement>> = (0..models.meshes.len()).map(|_| Vec::new()).collect();
    for component in &scene.components {
        if let Some(mesh) = models.of_model[component.model] {
            let scale = scene.models[component.model].scale;
            // Scale precedes rotation, so this decomposes without shear.
            let matrix =
                component.transform * DMat4::from_scale(scale) * model_grids[mesh].matrix();
            instances[mesh].push(Placement {
                reference: &component.reference,
                coverage: Some(component.coverage),
                matrix,
            });
        }
    }
    let mut drawn: HashMap<usize, Value> = HashMap::new();
    let instancing = |gltf: &mut Gltf, placements: &[Placement]| {
        let (mut translations, mut rotations, mut scales) = (Vec::new(), Vec::new(), Vec::new());
        for placement in placements {
            let (scale, rotation, translation) = placement.matrix.to_scale_rotation_translation();
            translations.push(translation.as_vec3().to_array());
            rotations.push(rotation.normalize().as_quat().to_array());
            scales.push(scale.as_vec3().to_array());
        }
        json!({
            "TRANSLATION": gltf.floats(&translations, "VEC3"),
            "ROTATION": gltf.floats(&rotations, "VEC4"),
            "SCALE": gltf.floats(&scales, "VEC3"),
        })
    };
    for ((mesh, encoded), placements) in models.meshes.iter().zip(&model_encoded).zip(&instances) {
        let primitives: Vec<Value> = mesh
            .primitives
            .iter()
            .zip(encoded)
            .map(|((color, _), encoded)| gltf.primitive(encoded, model_material(*color)))
            .collect();
        meshes.push(json!({ "name": mesh.name, "primitives": primitives }));
        let attributes = instancing(&mut gltf, placements);
        let references: Vec<&str> = placements.iter().map(|p| p.reference).collect();
        let node = nodes.len();
        for (index, placement) in placements.iter().enumerate() {
            if let Some(c) = placement.coverage {
                drawn.insert(c, json!({ "node": node, "index": index }));
            }
        }
        nodes.push(json!({
            "name": mesh.name,
            "mesh": meshes.len() - 1,
            "extensions": { INSTANCING: { "attributes": attributes } },
            "extras": { "references": references },
        }));
        children.push(node);
    }

    if !scene.proxies.is_empty() {
        let cube = Primitive::unit_cube();
        let grid = Grid::of([&cube]);
        let encoded = encode(&cube, grid, false);
        let primitive = gltf.primitive(&encoded, model_material(ModelMaterial::color(PROXY_COLOR)));
        meshes.push(json!({ "name": "proxy", "primitives": [primitive] }));
        let placements: Vec<Placement> = scene
            .proxies
            .iter()
            .map(|proxy| Placement {
                reference: &proxy.reference,
                coverage: None,
                matrix: proxy.transform * grid.matrix(),
            })
            .collect();
        let attributes = instancing(&mut gltf, &placements);
        let references: Vec<&str> = placements.iter().map(|p| p.reference).collect();
        nodes.push(json!({
            "name": "proxy",
            "mesh": meshes.len() - 1,
            "extensions": { INSTANCING: { "attributes": attributes } },
            "extras": { "references": references },
        }));
        children.push(nodes.len() - 1);
    }

    let geometry_bounds = compute_geometry_bounds(board, scene, &board_layers, models);
    let manifest =
        pcb_step::manifest::manifest(board, options, scene, &geometry_bounds, &|coverage| {
            drawn.get(&coverage).cloned()
        });
    if children.is_empty() {
        ensure!(
            options.outline == OutlinePolicy::Synthesize
                || (board.is_standalone_footprint() && !pcb_step::scene::selects_nothing(options)),
            pcb_step::Error::NothingToExport
        );
        return write_glb(
            json!({
                "asset": { "version": "2.0", "generator": "pcb-gltf" },
                "scene": 0,
                "scenes": [{ "name": name, "nodes": [0] }],
                "nodes": [{ "name": name, "extras": { "pcb": manifest } }],
            }),
            &[],
            sink,
        );
    }

    // Millimetres to metres, then z up to y up.
    let root = DMat4::from_rotation_x(-FRAC_PI_2) * DMat4::from_scale(DVec3::splat(0.001));
    nodes[0] = json!({
        "name": name,
        "matrix": matrix(root),
        "children": children,
        "extras": { "pcb": manifest },
    });

    let required = [MESHOPT, QUANTIZATION, INSTANCING];
    let mut extensions = required.to_vec();
    if gltf.materials.iter().any(|m| m.specular.is_some()) {
        extensions.push(SPECULAR);
    }
    let document = json!({
        "asset": { "version": "2.0", "generator": "pcb-gltf" },
        "extensionsUsed": extensions,
        "extensionsRequired": required,
        "scene": 0,
        "scenes": [{ "name": name, "nodes": [0] }],
        "nodes": nodes,
        "meshes": meshes,
        "materials": gltf.materials.iter().map(Material::json).collect::<Vec<_>>(),
        "accessors": gltf.accessors,
        "bufferViews": gltf.views,
        "buffers": [
            { "byteLength": gltf.bin.len() },
            { "byteLength": gltf.decoded, "extensions": { MESHOPT: { "fallback": true } } },
        ],
    });
    write_glb(document, &gltf.bin, sink)
}

fn write_glb(document: Value, bin: &[u8], sink: &mut dyn Write) -> Result<()> {
    let mut json = serde_json::to_vec(&document)?;
    json.resize(json.len().next_multiple_of(4), b' ');

    let total = 12 + 8 + json.len() + if bin.is_empty() { 0 } else { 8 + bin.len() };
    ensure!(
        total <= u32::MAX as usize,
        "GLB would be {total} bytes, over the format's 4 GiB limit"
    );
    sink.write_all(b"glTF")?;
    sink.write_all(&2u32.to_le_bytes())?;
    sink.write_all(&(total as u32).to_le_bytes())?;
    sink.write_all(&(json.len() as u32).to_le_bytes())?;
    sink.write_all(b"JSON")?;
    sink.write_all(&json)?;
    if !bin.is_empty() {
        sink.write_all(&(bin.len() as u32).to_le_bytes())?;
        sink.write_all(b"BIN\0")?;
        sink.write_all(bin)?;
    }
    Ok(())
}

fn compute_geometry_bounds(
    board: &Board,
    scene: &Scene,
    board_layers: &[(&Layer, &Primitive)],
    models: &Models,
) -> GeometryBounds {
    let mut body_bounds: Option<Bounds2> = None;
    let mut board_all: Option<Bounds2> = None;
    let mut board_z: Option<ZRange> = None;
    let expand_xy = |slot: &mut Option<Bounds2>, x: f64, y: f64| match slot {
        Some(b) => b.expand_point(x, y),
        None => {
            *slot = Some(Bounds2 {
                min_x: x,
                min_y: y,
                max_x: x,
                max_y: y,
            })
        }
    };
    let expand_z = |slot: &mut Option<ZRange>, z: f64| match slot {
        Some(r) => r.expand(z),
        None => *slot = Some(ZRange { min_z: z, max_z: z }),
    };
    for (layer, prim) in board_layers {
        for &[x, y, z] in &prim.positions {
            let (x, y, z) = (f64::from(x), f64::from(y), f64::from(z));
            if layer.kind == LayerKind::Body {
                expand_xy(&mut body_bounds, x, y);
            }
            expand_xy(&mut board_all, x, y);
            expand_z(&mut board_z, z);
        }
    }

    let placed: Vec<(usize, Aabb3)> = scene
        .components
        .par_iter()
        .filter_map(|component| {
            let mesh_idx = models.of_model[component.model]?;
            let scale = scene.models[component.model].scale;
            let placement = component.transform * DMat4::from_scale(scale);
            let mut aabb: Option<Aabb3> = None;
            for (_, prim) in &models.meshes[mesh_idx].primitives {
                for &p in &prim.positions {
                    let pt = placement
                        .transform_point3(DVec3::from(p.map(f64::from)))
                        .to_array();
                    match &mut aabb {
                        Some(b) => b.expand_point(pt),
                        None => aabb = Some(Aabb3::from_point(pt)),
                    }
                }
            }
            aabb.map(|b| (component.footprint, b))
        })
        .collect();

    let footprint_count = placed
        .iter()
        .map(|(fp, _)| fp + 1)
        .chain(scene.proxies.iter().map(|p| p.footprint + 1))
        .max()
        .unwrap_or(0)
        .max(
            board
                .footprint_models()
                .map(|m| m.footprint_index + 1)
                .max()
                .unwrap_or(0),
        );
    let mut components: Vec<Option<Aabb3>> = vec![None; footprint_count];
    let merge_aabb = |slot: &mut Option<Aabb3>, aabb: Aabb3| match slot {
        Some(b) => {
            b.expand_point(aabb.min);
            b.expand_point(aabb.max);
        }
        None => *slot = Some(aabb),
    };
    for (fp, aabb) in placed {
        merge_aabb(&mut components[fp], aabb);
    }
    for proxy in &scene.proxies {
        let mut aabb: Option<Aabb3> = None;
        for sx in [-0.5, 0.5] {
            for sy in [-0.5, 0.5] {
                for sz in [-0.5, 0.5] {
                    let pt = proxy
                        .transform
                        .transform_point3(DVec3::new(sx, sy, sz))
                        .to_array();
                    match &mut aabb {
                        Some(b) => b.expand_point(pt),
                        None => aabb = Some(Aabb3::from_point(pt)),
                    }
                }
            }
        }
        if let Some(aabb) = aabb {
            merge_aabb(&mut components[proxy.footprint], aabb);
        }
    }

    GeometryBounds {
        board: body_bounds.or(board_all),
        board_all,
        board_z,
        components,
    }
}

fn layer_extras(layer: &Layer, copper_layers: &[&str]) -> Value {
    let copper_side = |idx: u32| -> Option<&'static str> {
        let last = copper_layers.len().saturating_sub(1) as u32;
        if copper_layers.get(idx as usize) == Some(&"B.Cu") {
            Some("back")
        } else if idx == 0 {
            Some("front")
        } else if idx == last {
            Some("back")
        } else {
            None
        }
    };
    match layer.kind {
        LayerKind::Body => json!({ "layer": "body", "side": Value::Null }),
        LayerKind::Copper { layer } => json!({
            "layer": "copper",
            "side": copper_side(layer),
            "copperLayer": layer,
            "copperLayerName": copper_layers.get(layer as usize).copied(),
        }),
        LayerKind::Pads { layer: Some(layer) } => json!({
            "layer": "pads",
            "side": copper_side(layer),
            "copperLayer": layer,
            "copperLayerName": copper_layers.get(layer as usize).copied(),
        }),
        LayerKind::Pads { layer: None } => json!({
            "layer": "pads",
            "side": Value::Null,
            "barrel": true,
        }),
        LayerKind::Vias => json!({ "layer": "vias", "side": Value::Null }),
        LayerKind::Silkscreen { front } => json!({
            "layer": "silkscreen",
            "side": if front { "front" } else { "back" },
        }),
        LayerKind::Soldermask { front } => json!({
            "layer": "soldermask",
            "side": if front { "front" } else { "back" },
        }),
        LayerKind::Paste { front } => json!({
            "layer": "paste",
            "side": if front { "front" } else { "back" },
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meshopt_rs::vertex::buffer::decode_vertex_buffer;

    #[test]
    fn net_id_encoding_uses_u16_up_to_65535_and_u32_above() {
        let small = vec![0, 1, 1, 42, u16::MAX as u32];
        match encode_net_ids(&small) {
            EncodedNetIds::U16(bytes) => {
                let mut decoded = vec![[0u8; 4]; small.len()];
                decode_vertex_buffer(&mut decoded, &bytes).unwrap();
                let got: Vec<u32> = decoded
                    .iter()
                    .map(|b| {
                        assert_eq!([b[2], b[3]], [0, 0]);
                        u16::from_le_bytes([b[0], b[1]]) as u32
                    })
                    .collect();
                assert_eq!(got, small);
            }
            EncodedNetIds::U32(_) => panic!("expected U16 encoding for net ids <= 65535"),
        }

        let large = vec![0, 1, u16::MAX as u32, u16::MAX as u32 + 1, 100_000];
        match encode_net_ids(&large) {
            EncodedNetIds::U32(bytes) => {
                let mut decoded = vec![[0u8; 4]; large.len()];
                decode_vertex_buffer(&mut decoded, &bytes).unwrap();
                let got: Vec<u32> = decoded.iter().map(|b| u32::from_le_bytes(*b)).collect();
                assert_eq!(got, large);
            }
            EncodedNetIds::U16(_) => panic!("expected U32 encoding for net ids > 65535"),
        }
    }
}
