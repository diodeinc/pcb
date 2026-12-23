//! KiCad-specific S-expression helpers.
//!
//! This module groups KiCad-related parsing utilities in submodules:
//! - [`props`] - common "property-like" query helpers
//! - [`netlist`] - KiCad netlist (`kicadsexpr`) helpers
//! - [`footprint`] - KiCad footprint (`.kicad_mod`) helpers
//! - [`schematic`] - KiCad schematic (`.kicad_sch`) helpers
//! - [`symbol`] - KiCad symbol library (`.kicad_sym`) helpers
//! - [`embedded`] - embedded-file payload decoding
//! - [`overbar()`] - the overbar notation of KiCad 5.99 and older
//! - [`text_variables`] - `${NAME}` text-variable substitution

pub mod embedded;
pub mod footprint;
pub mod netlist;
mod overbar;
pub mod props;
pub mod schematic;
pub mod symbol;
pub mod text_variables;

pub use embedded::decode_embedded_payload;
pub use netlist::sheetpath;
pub use overbar::{OVERBAR_VERSION, overbar};
pub use props::{child_list, int_prop, string_list_prop, string_prop, sym_prop, yes_no_prop};
pub use schematic::{schematic_at, schematic_instance_paths, schematic_pins, schematic_properties};
pub use text_variables::substitute_text_variables;
