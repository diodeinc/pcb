//! The scene's identity and metadata as JSON (`pcb-scene/2`, scene mm).

use serde_json::{Value, json};

use crate::Options;
use crate::board::{AuthoredStackup, Board, Footprint, Mount, Physical, StackupLayerKind};
use crate::geom::{Transform, Vec2};
use crate::outline::Frame;
use crate::scene::{Scene, frame};

pub const SCHEMA: &str = "pcb-scene/2";

/// 3D axis-aligned bounding box in scene millimetres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Aabb3 {
    pub min: [f64; 3],
    pub max: [f64; 3],
}

impl Aabb3 {
    pub fn from_point(p: [f64; 3]) -> Self {
        Self { min: p, max: p }
    }

    pub fn expand_point(&mut self, p: [f64; 3]) {
        for i in 0..3 {
            self.min[i] = self.min[i].min(p[i]);
            self.max[i] = self.max[i].max(p[i]);
        }
    }

    fn to_json(self) -> Value {
        json!({
            "min": self.min,
            "max": self.max,
        })
    }
}

/// 2D axis-aligned bounding box in scene millimetres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bounds2 {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Bounds2 {
    pub fn expand_point(&mut self, x: f64, y: f64) {
        self.min_x = self.min_x.min(x);
        self.min_y = self.min_y.min(y);
        self.max_x = self.max_x.max(x);
        self.max_y = self.max_y.max(y);
    }

    pub fn union(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(a), Some(b)) => Some(Self {
                min_x: a.min_x.min(b.min_x),
                min_y: a.min_y.min(b.min_y),
                max_x: a.max_x.max(b.max_x),
                max_y: a.max_y.max(b.max_y),
            }),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        }
    }

    fn from_aabb3(aabb: Aabb3) -> Self {
        Self {
            min_x: aabb.min[0],
            min_y: aabb.min[1],
            max_x: aabb.max[0],
            max_y: aabb.max[1],
        }
    }

    fn to_json(self) -> Value {
        json!({
            "minX": self.min_x,
            "minY": self.min_y,
            "maxX": self.max_x,
            "maxY": self.max_y,
        })
    }
}

/// Z range in scene millimetres.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ZRange {
    pub min_z: f64,
    pub max_z: f64,
}

impl ZRange {
    pub fn expand(&mut self, z: f64) {
        self.min_z = self.min_z.min(z);
        self.max_z = self.max_z.max(z);
    }

    pub fn union(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(a), Some(b)) => Some(Self {
                min_z: a.min_z.min(b.min_z),
                max_z: a.max_z.max(b.max_z),
            }),
            (Some(x), None) | (None, Some(x)) => Some(x),
            (None, None) => None,
        }
    }

    fn from_aabb3(aabb: Aabb3) -> Self {
        Self {
            min_z: aabb.min[2],
            max_z: aabb.max[2],
        }
    }

    fn to_json(self) -> Value {
        json!({
            "minZ": self.min_z,
            "maxZ": self.max_z,
        })
    }
}

/// Geometry bounds supplied by the writer in scene millimetres (for placed
/// tessellated models and board meshes).
#[derive(Debug, Default)]
pub struct GeometryBounds {
    /// Board outline/body XY bounds in scene mm.
    pub board: Option<Bounds2>,
    /// All board layers (body + copper/mask/silk/paste) XY bounds in scene mm.
    pub board_all: Option<Bounds2>,
    /// All board layers Z range in scene mm.
    pub board_z: Option<ZRange>,
    /// Per-footprint 3D AABB of placed models/proxies in scene mm, indexed by
    /// footprint index.
    pub components: Vec<Option<Aabb3>>,
}

/// `instance` gives where the writer drew each coverage entry.
pub fn manifest(
    board: &Board,
    options: &Options,
    scene: &Scene,
    bounds: &GeometryBounds,
    instance: &dyn Fn(usize) -> Option<Value>,
) -> Value {
    let frame = frame(board, options);
    let physical = board.physical();
    let mut proxy = vec![false; board.footprints.len()];
    for p in &scene.proxies {
        proxy[p.footprint] = true;
    }

    let scene_without_components = Bounds2::union(bounds.board, bounds.board_all);
    let scene_z_without_components = bounds.board_z;
    let mut scene_bounds = scene_without_components;
    let mut scene_bounds_without_dnp = scene_without_components;
    let mut scene_z = scene_z_without_components;
    let mut scene_z_without_dnp = scene_z_without_components;

    let mut footprints: Vec<Value> = board
        .footprints
        .iter()
        .enumerate()
        .map(|(index, fp)| {
            let at = frame.point(fp.at);
            let comp_bounds = bounds.components.get(index).copied().flatten();
            if let Some(aabb) = comp_bounds {
                let xy = Some(Bounds2::from_aabb3(aabb));
                let z = Some(ZRange::from_aabb3(aabb));
                scene_bounds = Bounds2::union(scene_bounds, xy);
                scene_z = ZRange::union(scene_z, z);
                if !fp.dnp {
                    scene_bounds_without_dnp = Bounds2::union(scene_bounds_without_dnp, xy);
                    scene_z_without_dnp = ZRange::union(scene_z_without_dnp, z);
                }
            }
            let fp_bounds = footprint_bounds(fp, frame, &physical);
            let path = footprint_path(fp);
            let description = footprint_description(fp);
            let properties: Vec<[&str; 2]> = fp
                .properties
                .iter()
                .map(|(k, v)| [k.as_ref(), v.as_ref()])
                .collect();
            json!({
                "reference": fp.reference,
                "uuid": fp.uuid,
                "libId": fp.lib_id,
                "value": fp.value,
                "path": path,
                "description": description,
                "properties": properties,
                "side": if fp.back { "back" } else { "front" },
                "at": [at.x, at.y],
                "rotation": fp.rotation,
                "dnp": fp.dnp,
                "mount": match fp.mount {
                    Mount::Smd => "smd",
                    Mount::ThroughHole => "through_hole",
                    Mount::Unspecified => "unspecified",
                },
                "excludeFromBom": fp.exclude_from_bom,
                "excludeFromPosFiles": fp.exclude_from_pos,
                "boardOnly": fp.board_only,
                "nets": fp.nets,
                "proxy": proxy[index],
                "componentBounds": comp_bounds.map(Aabb3::to_json),
                "footprintBounds": fp_bounds.map(Aabb3::to_json),
                "models": [],
            })
        })
        .collect();
    for (index, entry) in scene.coverage.models.iter().enumerate() {
        let mut model = json!({
            "model": entry.model,
            "status": entry.status,
            "detail": entry.detail,
        });
        if let Some(instance) = instance(index) {
            model["instance"] = instance;
        }
        footprints[entry.footprint]["models"]
            .as_array_mut()
            .unwrap()
            .push(model);
    }
    let mut nets: Vec<(&str, u32)> = board.nets.iter().map(|(n, i)| (*n, *i)).collect();
    nets.sort_by_key(|(_, id)| *id);
    debug_assert!(
        nets.iter()
            .enumerate()
            .all(|(i, (_, id))| *id == (i + 1) as u32),
        "net ids must stay 1..=nets.len() to match _NET_ID"
    );
    let stackup = board
        .authored_stackup
        .as_ref()
        .map(|s| stackup_json(board, s));
    json!({
        "schema": SCHEMA,
        "board": {
            "thickness": board.thickness,
            "copperLayers": board.copper_layers,
            "copperZ": physical.copper_z,
            "nets": nets.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            "syntheticOutline": scene.synthetic_outline,
            "stackup": stackup,
            "bounds": bounds.board.map(Bounds2::to_json),
        },
        "sceneBounds": scene_bounds.map(Bounds2::to_json),
        "sceneBoundsWithoutDnp": scene_bounds_without_dnp.map(Bounds2::to_json),
        "sceneBoundsWithoutComponents": scene_without_components.map(Bounds2::to_json),
        "sceneZRange": scene_z.map(ZRange::to_json),
        "sceneZRangeWithoutDnp": scene_z_without_dnp.map(ZRange::to_json),
        "sceneZRangeWithoutComponents": scene_z_without_components.map(ZRange::to_json),
        "complete": scene.coverage.is_complete(),
        "footprints": footprints,
    })
}

fn stackup_json(board: &Board, stackup: &AuthoredStackup) -> Value {
    let layers: Vec<Value> = stackup
        .layers
        .iter()
        .map(|layer| {
            let copper_role = (layer.kind == StackupLayerKind::Copper)
                .then(|| board.copper_role_of(&layer.name))
                .flatten();
            json!({
                "name": layer.name,
                "sublayerIndex": layer.sublayer_index,
                "kind": layer.kind.as_str(),
                "side": layer.side.map(|s| s.as_str()),
                "layerType": layer.layer_type,
                "thickness": layer.thickness,
                "color": layer.color,
                "material": layer.material,
                "epsilonR": layer.epsilon_r,
                "lossTangent": layer.loss_tangent,
                "copperRole": copper_role,
                "dielectricForm": layer.dielectric_form,
            })
        })
        .collect();
    json!({
        "layers": layers,
        "copperFinish": stackup.copper_finish,
        "dielectricConstraints": stackup.dielectric_constraints,
        "edgeConnector": stackup.edge_connector,
        "castellatedPads": stackup.castellated_pads,
        "edgePlating": stackup.edge_plating,
    })
}

fn footprint_path<'a>(fp: &'a Footprint<'a>) -> Option<&'a str> {
    fp.properties
        .iter()
        .find_map(|(k, v)| {
            (k.eq_ignore_ascii_case("Path") && !v.trim().is_empty()).then_some(v.trim())
        })
        .or_else(|| {
            fp.kicad_path
                .as_deref()
                .map(str::trim)
                .filter(|p| !p.is_empty())
        })
}

fn footprint_description<'a>(fp: &'a Footprint<'a>) -> Option<&'a str> {
    fp.description
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .or_else(|| {
            fp.properties.iter().find_map(|(k, v)| {
                let v = v.trim();
                (k.eq_ignore_ascii_case("Description") && !v.is_empty() && v != "~").then_some(v)
            })
        })
}

/// 3D AABB of a footprint's pads in scene millimetres.
fn footprint_bounds(fp: &Footprint, frame: Frame, physical: &Physical) -> Option<Aabb3> {
    let (lo, hi) = fp.extent?;
    // The footprint's frame has y down; the scene frame has y up.
    let (lo, hi) = (Vec2::new(lo.x, -hi.y), Vec2::new(hi.x, -lo.y));
    let placement = Transform::translation(frame.point(fp.at).extend(0.0))
        .then(&Transform::rotation_z(fp.rotation.to_radians()));
    let (z_min, z_max) = if fp.has_tht_pad || fp.mount == Mount::ThroughHole {
        (
            -physical.back_copper,
            physical.body_top + physical.front_copper,
        )
    } else if fp.back {
        (-physical.back_copper, 0.0)
    } else {
        (physical.body_top, physical.body_top + physical.front_copper)
    };
    let corners = [
        Vec2::new(lo.x, lo.y),
        Vec2::new(hi.x, lo.y),
        Vec2::new(hi.x, hi.y),
        Vec2::new(lo.x, hi.y),
    ];
    let mut aabb: Option<Aabb3> = None;
    for c in corners {
        let p = placement.point(c.extend(0.0));
        for z in [z_min, z_max] {
            let pt = [p.x, p.y, z];
            match &mut aabb {
                Some(b) => b.expand_point(pt),
                None => aabb = Some(Aabb3::from_point(pt)),
            }
        }
    }
    aabb
}
