//! Optional dependency recording for one `pcb build` process. Resolution, Rayon
//! workers and linked schematic loaders all contribute to the same report.
use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[derive(Default, serde::Serialize)]
pub struct BuildInputs {
    files: Mutex<BTreeSet<String>>,
    directories: Mutex<BTreeSet<String>>,
    // Watch only changes to the set of immediate child directories here.
    // A new subtree may contain a package that overrides a vendored dependency.
    subdirectory_parents: Mutex<BTreeSet<String>>,
}

static INPUTS: OnceLock<BuildInputs> = OnceLock::new();

pub fn start() -> &'static BuildInputs {
    INPUTS.get_or_init(Default::default)
}

pub fn file(path: &Path) {
    if let Some(inputs) = INPUTS.get() {
        record(&inputs.files, path);
    }
}

// Discovery walks a canonical root without following symlinks. Avoid extra
// filesystem calls for each absent manifest; existing ones go through read_file.
pub(crate) fn manifest(dir: &Path) {
    if let Some(inputs) = INPUTS.get()
        && dir.is_absolute()
    {
        inputs
            .files
            .lock()
            .unwrap()
            .insert(dir.join("pcb.toml").to_string_lossy().into_owned());
    }
}

pub(crate) fn subdirectory_parent(dir: &Path) {
    if let Some(inputs) = INPUTS.get()
        && dir.is_absolute()
    {
        inputs
            .subdirectory_parents
            .lock()
            .unwrap()
            .insert(dir.to_string_lossy().into_owned());
    }
}

pub fn directory(path: &Path) {
    if let Some(inputs) = INPUTS.get() {
        record(&inputs.directories, path);
    }
}

// Watch the spelling used by the caller as well as the target. For a missing
// input below a symlink, resolve the deepest existing prefix instead.
fn record(paths: &Mutex<BTreeSet<String>>, path: &Path) {
    let Ok(absolute) = std::path::absolute(path) else {
        return;
    };
    if !paths.lock().unwrap().insert(
        crate::normalize_path(&absolute)
            .to_string_lossy()
            .into_owned(),
    ) {
        return;
    }
    for prefix in absolute.ancestors() {
        if let Ok(mut target) = prefix.canonicalize() {
            target.push(absolute.strip_prefix(prefix).unwrap());
            paths.lock().unwrap().insert(
                crate::normalize_path(&target)
                    .to_string_lossy()
                    .into_owned(),
            );
            break;
        }
    }
}
