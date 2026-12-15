//! The Zener fixture harness, shared verbatim from pcb-kicad-sch's tests.

#[path = "../../pcb-kicad-sch/tests/common/mod.rs"]
mod kicad_sch_common;

pub use kicad_sch_common::{compile_fixture, pin_point, share_channels, test_data_dir};
