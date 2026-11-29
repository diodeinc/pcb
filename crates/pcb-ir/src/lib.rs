//! Intermediate representations, geometry passes, and renderers for PCB
//! fabrication data.
//!
//! The crate is organized MLIR-style:
//!
//! - [`geom`] is the shared geometry substrate: points, transforms, path
//!   commands, regularized regions, primitive shapes, and the flat
//!   [`geom::PathArena`] every dialect document embeds.
//! - [`dialects`] hold the representations at each level of lowering, and
//!   the passes that lower one into the next:
//!   - [`dialects::ipc`] is the source dialect: a [`dialects::ipc::Design`]
//!     holds every Step's features once, with the layout graph that places
//!     them. It lowers to artwork, to the assembly dialect, and to NC.
//!   - [`dialects::artwork`] is an ordered stream of fabrication objects per
//!     layer, which composes to [`dialects::mask`], a final positive image.
//!   - [`dialects::assembly`] joins components, packages, BOM and AVL facts
//!     with the layout and lowers to [`dialects::placement`].
//!   - [`dialects::nc`] carries drill and rout data.
//!   - [`dialects::physical`] is a derived view of a design: lands, holes,
//!     terminations and surface openings as they are built.
//!   - [`dialects::kicad`] is a writer-side model of a generated KiCad board.
//! - [`import`] reads a source format into its dialect and does nothing else:
//!   [`import::ipc2581`] turns a parsed IPC-2581 file into a
//!   [`dialects::ipc::Design`].
//! - [`render`] turns artwork and mask documents into SVG, PNG, PDF, or
//!   terminal output.
//!
//! All geometry is canonically in millimeters.
//!
//! All dialects, imports, geometry passes, and SVG/PNG renderers support
//! `wasm32-unknown-unknown`. Copper balancing runs sequentially on WebAssembly;
//! native builds retain parallel per-layer solves. Terminal renderers are
//! available only on native targets. Rasterization requires no system fonts.

pub mod dialects;
pub mod geom;
pub mod import;
pub mod render;
