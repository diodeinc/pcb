//! The IPC-2581 importer: a parsed file in, one [`Design`] of the IPC dialect
//! out.

use crate::geom::Resolution;
use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result, bail};
use ipc2581::types::{
    ConcentricShape, FillProperty, HoleShape as IpcHoleShape, LayerFunction, LineDescGroup,
    LineEnd, LineProperty, PadUse, PlatingStatus, Polarity, PolyStep, SlotShape, StandardPrimitive,
    UserPrimitive, UserShapeType, Xform,
    ecad::{Datum, FeatureShape, Layer, SetFeature, Step, StepRepeat, StepType, StrokePath},
};
use ipc2581::{Interner, Ipc2581, Symbol};

use crate::dialects::assembly::{BomReferenceId, PackageDefinitionId, Population};
use crate::dialects::ipc::attributes::*;
use crate::dialects::ipc::design::StepLayer;
use crate::dialects::ipc::stackup::{feature_definitely_spans_layer, physical_stackup_layers};
use crate::dialects::ipc::*;
use crate::geom::Polarity as GeometryPolarity;
use crate::geom::*;

// The parsed file has a `Layer` and a `Polarity` of its own.
type GeometryDocument = crate::dialects::ipc::Document;
type GeometryLayer = crate::dialects::ipc::Layer;
type GeometryFeature = crate::dialects::ipc::Feature;

mod assembly;
mod copper_balance;
mod design;
mod features;
mod intent;
mod layout;
mod primitives;
mod specs;
#[cfg(test)]
mod tests;

#[cfg(test)]
use self::design::*;
pub use self::design::{extract_layer, extract_layer_for_view, import_design};
#[cfg(test)]
pub(crate) use self::features::extract_step_layer_local;
pub use self::features::{StepFiducial, extract_step_fiducials};
pub use self::layout::{extract_layout, primary_step, step_repeat_transform};
pub use self::primitives::polygon_contour;
use self::{copper_balance::*, features::*, intent::*, layout::*, primitives::*, specs::*};
