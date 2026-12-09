//! ODB++Design product models: loading and specification validation.
//!
//! [`Job::load`] reads a product model from a directory, a tar or gzip tar
//! archive, or a zip archive, decompressing `.Z` members. [`validate`] checks
//! it against the ODB++Design 8.1 specification and reports every finding as a
//! [`Diagnostic`] with a stable code, so callers can gate on errors and track
//! warnings by kind.

mod compress;
mod contour;
mod job;
mod symbol;
mod sysattr;
mod text;
mod validate;

pub use job::{Job, JobFile};
pub use validate::{Diagnostic, Report, Severity, validate};
