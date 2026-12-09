//! ODB++Design product models: loading and specification validation.
//!
//! [`Job::load`] reads a product model from a directory, a tar or gzip tar
//! archive, or a zip archive, decompressing `.Z` members. [`validate`] checks
//! it against the ODB++Design 8.1 specification and reports every finding as a
//! [`Diagnostic`] with a stable code, so callers can gate on errors and track
//! warnings by kind.

use std::sync::OnceLock;

mod compress;
mod contour;
mod job;
mod symbol;
mod sysattr;
mod text;
mod validate;

pub use job::{Job, JobFile};
pub use validate::{Diagnostic, Report, Severity, validate};

/// Shared worker pool capped at 4 threads to avoid per-thread allocator arena bloat.
pub(crate) fn pool() -> &'static rayon::ThreadPool {
    static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
    POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .clamp(1, 4);
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .expect("rayon thread pool")
    })
}
