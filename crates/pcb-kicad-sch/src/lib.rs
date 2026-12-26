//! Pure KiCad schematic document model and electrical analysis.
//!
//! This crate owns a deliberately small modern `.kicad_sch` document model.
//! Zener netlists and persisted KiCad documents reduce independently into the
//! same source-independent connectivity graph before comparison.
//! The crate performs no filesystem operations; callers supply and persist
//! schematic sources.

pub(crate) const CONNECTION_GRID_MM: f64 = 1.27;
pub(crate) const GEOMETRY_EPS_MM: f64 = 1.0e-9;

/// A sorted `Vec`, which compiles to far less WASM than a B-tree. Build large
/// maps with `collect` or `extend`: inserting out of order shifts the tail.
pub type BTreeMap<K, V> = litemap::LiteMap<K, V>;

mod component_slots;
pub mod connectivity;
mod cut;
mod field_autoplace;
mod hierarchy;
pub mod identity;
pub mod kicad;
pub mod model;
mod net_symbols;
mod placement;
mod project;
#[cfg(target_arch = "wasm32")]
mod rayon;
pub mod reconcile;
mod repair;
mod root_interface;
mod sheet_placements;
mod source;
mod symbol;

pub mod analysis;
mod compose;

#[cfg(not(target_arch = "wasm32"))]
use ::rayon;
pub use compose::power_symbol_drivers;
pub use field_autoplace::{Bounds, autoplace_symbol_fields};
pub use identity::{
    SymbolSlotKey, canonical_component_path, deterministic_uuid, normalize_schematic_path,
    root_page_id,
};
pub use kicad::parse_kicad_sch_page;
pub use model::{
    FieldHorizontalJustify, FieldJustify, FieldVerticalJustify, Graphic, GraphicKind, GraphicText,
    Junction, Label, LabelKind, LabelShape, LabelSpin, MirrorAxis, NoConnect, Paper, PinInstance,
    Point, Rotation, SchDocument, SchItem, SchPage, Sheet, SheetPin, Symbol, SymbolDefinition,
    SymbolField, SymbolInstance, SymbolLibrary, TextEffects, TextSize, Wire,
};
pub use net_symbols::NetSymbolSpec;
pub use placement::off_page_warnings;
pub use project::{
    LoadedProject, MissingSchematic, load_available_project, load_project, project_root_schematics,
    sheet_file,
};
pub use repair::{
    ConnectivityRepairIntent, NetDriverKind, plan_connectivity_repair, verify_connectivity_repair,
};
pub use sheet_placements::{restore_sheet_placements, sync_sheet_placements};
pub use source::patch_page_source;
pub use symbol::PlacedPin;
