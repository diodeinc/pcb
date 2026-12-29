//! The scene's identity and metadata as JSON (`pcb-scene/2`, scene mm).

use serde_json::{Value, json};

use crate::Options;
use crate::board::{AuthoredStackup, Board, Footprint, Mount, Physical, is_dielectric_name};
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
    pub fn from_points(points: impl IntoIterator<Item = [f64; 3]>) -> Option<Self> {
        let mut iter = points.into_iter();
        let first = iter.next()?;
        let mut aabb = Self {
            min: first,
            max: first,
        };
        for p in iter {
            for i in 0..3 {
                aabb.min[i] = aabb.min[i].min(p[i]);
                aabb.max[i] = aabb.max[i].max(p[i]);
            }
        }
        Some(aabb)
    }

    pub fn union(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(a), Some(b)) => Some(Self {
                min: std::array::from_fn(|i| a.min[i].min(b.min[i])),
                max: std::array::from_fn(|i| a.max[i].max(b.max[i])),
            }),
            (a, b) => a.or(b),
        }
    }

    pub fn to_json(self) -> Value {
        json!({ "min": self.min, "max": self.max })
    }

    fn xy_json(self) -> Value {
        json!({
            "minX": self.min[0],
            "minY": self.min[1],
            "maxX": self.max[0],
            "maxY": self.max[1],
        })
    }

    fn z_json(self) -> Value {
        json!({ "minZ": self.min[2], "maxZ": self.max[2] })
    }
}

/// Geometry bounds supplied by the writer in scene millimetres (for placed
/// tessellated models and board meshes).
#[derive(Debug, Default)]
pub struct GeometryBounds {
    /// Board outline/body bounds in scene mm.
    pub board: Option<Aabb3>,
    /// All board layers (body + copper/mask/silk/paste) bounds in scene mm.
    pub board_all: Option<Aabb3>,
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
    let physical = crate::scene::physical(board, options);
    let mut proxy = vec![false; board.footprints.len()];
    for p in &scene.proxies {
        proxy[p.footprint] = true;
    }

    let mut footprints: Vec<Value> = board
        .footprints
        .iter()
        .enumerate()
        .map(|(index, fp)| {
            let at = frame.point(fp.at);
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
                "path": prop(fp, "Path").or_else(|| trimmed(fp.kicad_path.as_deref())),
                "description": trimmed(fp.description.as_deref())
                    .or_else(|| prop(fp, "Description").filter(|&d| d != "~")),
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
                "footprintBounds": footprint_bounds(fp, frame, &physical).map(Aabb3::to_json),
                "models": [],
            })
        })
        .collect();
    add_models(&mut footprints, scene, instance);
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
    let mut manifest = json!({
        "schema": SCHEMA,
        "board": {
            "thickness": board.thickness,
            "copperLayers": board.copper_layers,
            "copperZ": physical.copper_z,
            "nets": nets.iter().map(|(n, _)| n).collect::<Vec<_>>(),
            "syntheticOutline": scene.synthetic_outline,
            "stackup": stackup,
        },
        "complete": scene.coverage.is_complete(),
        "footprints": footprints,
    });
    add_bounds(&mut manifest, bounds);
    manifest
}

/// Add the `bounds` of the board, of each footprint's models and of the
/// whole scene.
pub fn add_bounds(manifest: &mut Value, bounds: &GeometryBounds) {
    let without_components = Aabb3::union(bounds.board, bounds.board_all);
    let (mut all, mut without_dnp) = (without_components, without_components);
    let footprints = manifest["footprints"].as_array_mut();
    for (index, footprint) in footprints.into_iter().flatten().enumerate() {
        let component = bounds.components.get(index).copied().flatten();
        all = Aabb3::union(all, component);
        if footprint["dnp"] != true {
            without_dnp = Aabb3::union(without_dnp, component);
        }
        footprint["componentBounds"] = json!(component.map(Aabb3::to_json));
    }
    manifest["board"]["bounds"] = json!(bounds.board.map(Aabb3::xy_json));
    for (scope, bounds) in [
        ("", all),
        ("WithoutDnp", without_dnp),
        ("WithoutComponents", without_components),
    ] {
        manifest[format!("sceneBounds{scope}")] = json!(bounds.map(Aabb3::xy_json));
        manifest[format!("sceneZRange{scope}")] = json!(bounds.map(Aabb3::z_json));
    }
}

/// Add what became of each model to the `models` of the footprint it is of.
/// `instance` gives where the writer drew each coverage entry.
pub fn add_models(
    footprints: &mut [Value],
    scene: &Scene,
    instance: &dyn Fn(usize) -> Option<Value>,
) {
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
}

fn normalize_keyword<'a>(value: &'a str, known: &[&'static str]) -> &'a str {
    known
        .iter()
        .copied()
        .find(|k| value.eq_ignore_ascii_case(k))
        .unwrap_or(value)
}

fn stackup_json(board: &Board, stackup: &AuthoredStackup) -> Value {
    let layers: Vec<Value> = stackup
        .layers
        .iter()
        .map(|layer| {
            let name = layer.name.as_ref();
            let kind = if name.ends_with(".Cu") {
                "Copper"
            } else if name.eq_ignore_ascii_case("F.SilkS") || name.eq_ignore_ascii_case("B.SilkS") {
                "Silkscreen"
            } else if name.eq_ignore_ascii_case("F.Paste") || name.eq_ignore_ascii_case("B.Paste") {
                "SolderPaste"
            } else if name.eq_ignore_ascii_case("F.Mask") || name.eq_ignore_ascii_case("B.Mask") {
                "SolderMask"
            } else if is_dielectric_name(name) {
                "Dielectric"
            } else {
                "Other"
            };
            let side = if name.starts_with("F.") {
                Some("Front")
            } else if name.starts_with("B.") {
                Some("Back")
            } else {
                None
            };
            let copper_role = (kind == "Copper").then(|| {
                let idx = board.copper_layers.iter().position(|&c| c == name)?;
                let role = (*board.copper_layer_roles.get(idx)?)?;
                Some(normalize_keyword(role, crate::board::COPPER_ROLES))
            });
            let dielectric_form = (kind == "Dielectric").then(|| {
                layer
                    .layer_type
                    .as_deref()
                    .map(|ty| normalize_keyword(ty, &["core", "prepreg"]))
            });
            json!({
                "name": name,
                "sublayerIndex": layer.sublayer_index,
                "kind": kind,
                "side": side,
                "layerType": layer.layer_type,
                "thickness": layer.thickness,
                "color": layer.color,
                "material": layer.material,
                "epsilonR": layer.epsilon_r,
                "lossTangent": layer.loss_tangent,
                "copperRole": copper_role.flatten(),
                "dielectricForm": dielectric_form.flatten(),
            })
        })
        .collect();
    json!({
        "layers": layers,
        "copperFinish": stackup.copper_finish,
        "dielectricConstraints": stackup.dielectric_constraints,
        "edgeConnector": stackup
            .edge_connector
            .as_deref()
            .map(|v| normalize_keyword(v, &["yes", "bevelled"])),
        "castellatedPads": stackup.castellated_pads,
        "edgePlating": stackup.edge_plating,
    })
}

fn trimmed(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn prop<'a>(fp: &'a Footprint<'a>, key: &str) -> Option<&'a str> {
    fp.properties.iter().find_map(|(k, v)| {
        k.eq_ignore_ascii_case(key)
            .then(|| trimmed(Some(v.as_ref())))
            .flatten()
    })
}

/// 3D AABB of a footprint's pads in scene millimetres.
fn footprint_bounds(fp: &Footprint, frame: Frame, physical: &Physical) -> Option<Aabb3> {
    let (lo, hi) = fp.extent?;
    // The footprint's frame has y down; the scene frame has y up.
    let (lo, hi) = (Vec2::new(lo.x, -hi.y), Vec2::new(hi.x, -lo.y));
    let placement = Transform::translation(frame.point(fp.at).extend(0.0))
        .then(&Transform::rotation_z(fp.rotation.to_radians()));
    let (bottom, top) = physical.copper_surface();
    let (z_min, z_max) = if fp.has_tht_pad || fp.mount == Mount::ThroughHole {
        (bottom, top)
    } else if fp.back {
        (bottom, 0.0)
    } else {
        (physical.core_top, top)
    };
    let corners = [
        Vec2::new(lo.x, lo.y),
        Vec2::new(hi.x, lo.y),
        Vec2::new(hi.x, hi.y),
        Vec2::new(lo.x, hi.y),
    ];
    Aabb3::from_points(corners.into_iter().flat_map(|c| {
        let p = placement.point(c.extend(0.0));
        [[p.x, p.y, z_min], [p.x, p.y, z_max]]
    }))
}
