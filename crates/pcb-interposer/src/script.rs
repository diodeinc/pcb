//! The passes over the board that need KiCad: Python in `scripts/`, run in
//! KiCad's own interpreter.
//!
//! Each script takes a JSON request and writes a JSON reply;
//! `scripts/interposer.py`, which they all import, states the contract.
//! [`Rules`] carries the board's rules to them, so a script repeats no
//! number the generated board already states.

use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::bed::Bed;
use crate::emit::{
    EDGE_CLEARANCE_MM, HV_CLASSES, Layers, POUR_CLEARANCE_MM, VIA_DIA_MM, VIA_DRILL_MM,
};

/// One of the crate's Python scripts.
pub(crate) struct Script {
    name: &'static str,
    source: &'static str,
}

macro_rules! script {
    ($name:literal) => {
        Script {
            name: $name,
            source: include_str!(concat!("../scripts/", $name, ".py")),
        }
    };
}

pub(crate) const DSN_EXPOSE: Script = script!("dsn_expose");
pub(crate) const GUARD_ADD: Script = script!("guard_add");
pub(crate) const GUARD_REMOVE: Script = script!("guard_remove");
pub(crate) const PLACE: Script = script!("place");
pub(crate) const REPAIR: Script = script!("repair");
pub(crate) const STITCH: Script = script!("stitch");
pub(crate) const UNCONNECTED: Script = script!("unconnected");
pub(crate) const UNROUTE: Script = script!("unroute");

/// What the scripts import.
const SHARED: Script = script!("interposer");

/// Rule areas of this name are the routing guards ([`crate::guard`]).
const GUARD_NAME: &str = "routing-guard";

/// The board's rules as the scripts need them (`Rules` in
/// `scripts/interposer.py`), in mm.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Rules {
    guard_name: &'static str,
    via_dia: f64,
    via_drill: f64,
    edge_clearance: f64,
    /// The GND pour's clearance to foreign copper.
    pour_clearance: f64,
    /// The clearance bare copper keeps at high voltage, on a bed with any.
    hv_exposed: Option<f64>,
    hv_classes: [&'static str; 2],
}

impl Rules {
    pub fn new(bed: Bed, layers: Layers) -> Self {
        Self {
            guard_name: GUARD_NAME,
            via_dia: VIA_DIA_MM,
            via_drill: VIA_DRILL_MM,
            edge_clearance: EDGE_CLEARANCE_MM,
            pour_clearance: layers.uniform_clearance(bed).unwrap_or(POUR_CLEARANCE_MM),
            hv_exposed: bed.hv_clearance().map(|hv| hv.exposed),
            hv_classes: HV_CLASSES,
        }
    }
}

/// Run `script` on `request` and return its reply. A script that writes
/// none replies `null`, which is `()`.
pub(crate) fn run<T: DeserializeOwned>(script: &Script, request: &impl Serialize) -> Result<T> {
    let dir = pcb_kicad::private_temp_dir().context("create script directory")?;
    let write = |name: &str, contents: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        Ok::<_, anyhow::Error>(path)
    };
    write(&format!("{}.py", SHARED.name), SHARED.source)?;
    let request = write("request.json", &serde_json::to_string(request)?)?;
    let reply = write("reply.json", "null")?;
    pcb_kicad::PythonScriptBuilder::new(script.source)
        .python_path(dir.path().to_string_lossy())
        .arg(request.to_string_lossy())
        .arg(reply.to_string_lossy())
        .run()
        .with_context(|| format!("run {}.py", script.name))?;
    let reply = std::fs::read_to_string(&reply).context("read script reply")?;
    serde_json::from_str(&reply).with_context(|| format!("parse the reply of {}.py", script.name))
}

/// A request that names only the board.
pub(crate) fn board(path: &Path) -> serde_json::Value {
    serde_json::json!({ "board": path })
}
