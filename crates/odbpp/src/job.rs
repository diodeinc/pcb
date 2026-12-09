//! Loading product models from directories and archives into memory.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::compress;

/// One file of a product model, with `.Z` compression already undone.
#[derive(Debug, Clone)]
pub struct JobFile {
    /// Path relative to the product model root, as stored, without `.Z`.
    pub path: String,
    pub data: Vec<u8>,
    /// Whether the file was stored `.Z` compressed.
    pub compressed: bool,
}

/// One ODB++ product model: every file under the directory that holds
/// `matrix/matrix`.
#[derive(Debug, Clone)]
pub struct Job {
    /// Where the model came from: the input path, plus the root inside it.
    pub source: String,
    /// Keyed by lowercase root-relative path. ODB++ entity names are
    /// lowercase on disk, but writers differ, so lookups ignore case.
    files: BTreeMap<String, JobFile>,
    pub(crate) load_problems: Vec<LoadProblem>,
}

/// A file that could not be read, or was stored in a way the specification
/// does not allow but could still be read.
#[derive(Debug, Clone)]
pub(crate) struct LoadProblem {
    pub path: String,
    pub message: String,
    /// The file could not be read at all.
    pub fatal: bool,
}

/// Decode a `.Z` member. Some writers store zip or gzip data under `.Z`;
/// those still decode, with a note.
fn decompress_member(data: &[u8]) -> Result<(Vec<u8>, Option<&'static str>), String> {
    if data.starts_with(b"PK") {
        let mut archive =
            zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| e.to_string())?;
        if archive.len() != 1 {
            return Err(format!("zip data with {} members", archive.len()));
        }
        let mut plain = Vec::new();
        archive
            .by_index(0)
            .and_then(|mut entry| Ok(entry.read_to_end(&mut plain)?))
            .map_err(|e| e.to_string())?;
        return Ok((plain, Some("is a zip archive; .Z files use UNIX compress")));
    }
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut plain = Vec::new();
        flate2::read::MultiGzDecoder::new(data)
            .read_to_end(&mut plain)
            .map_err(|e| e.to_string())?;
        return Ok((plain, Some("is gzip data; .Z files use UNIX compress")));
    }
    compress::decompress(data).map(|plain| (plain, None))
}

impl Job {
    /// Every product model in a directory tree, a tar, gzip tar, or zip
    /// archive. An input holding several models yields each.
    pub fn load(path: &Path) -> Result<Vec<Job>> {
        let label = path.display().to_string();
        let entries = if path.is_dir() {
            read_dir_tree(path)?
        } else {
            let bytes = fs::read(path).with_context(|| format!("reading {label}"))?;
            read_archive(&bytes).with_context(|| format!("reading archive {label}"))?
        };
        let jobs = Self::from_files(&label, entries);
        if jobs.is_empty() {
            bail!("{label}: no ODB++ product model (no matrix/matrix file)");
        }
        Ok(jobs)
    }

    /// Group in-memory files into product models by their `matrix/matrix`.
    /// Paths use `/`; files outside every model are ignored.
    pub fn from_files(
        source: &str,
        entries: impl IntoIterator<Item = (String, Vec<u8>)>,
    ) -> Vec<Job> {
        let entries: Vec<(String, Vec<u8>)> = entries
            .into_iter()
            .map(|(path, data)| (normalize(&path), data))
            .collect();
        let mut roots: Vec<String> = entries
            .iter()
            .filter_map(|(path, _)| {
                let lower = path.to_ascii_lowercase();
                if lower == "matrix/matrix" {
                    Some(String::new())
                } else {
                    lower
                        .strip_suffix("/matrix/matrix")
                        .map(|root| path[..root.len() + 1].to_string())
                }
            })
            .collect();
        roots.sort_by_key(|root| std::cmp::Reverse(root.len()));
        roots.dedup();

        let mut jobs: Vec<Job> = roots
            .iter()
            .map(|root| Job {
                source: if root.is_empty() {
                    source.to_string()
                } else {
                    format!("{source}:{}", root.trim_end_matches('/'))
                },
                files: BTreeMap::new(),
                load_problems: Vec::new(),
            })
            .collect();
        for (path, data) in entries {
            let Some(index) = roots.iter().position(|root| {
                path.len() > root.len()
                    && path
                        .get(..root.len())
                        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(root))
            }) else {
                continue;
            };
            let relative = path[roots[index].len()..].to_string();
            jobs[index].insert(relative, data);
        }
        jobs.sort_by(|a, b| a.source.cmp(&b.source));
        jobs
    }

    fn insert(&mut self, path: String, data: Vec<u8>) {
        let (path, data, compressed) = match path.strip_suffix(".Z") {
            Some(stem) => match decompress_member(&data) {
                Ok((plain, note)) => {
                    if let Some(note) = note {
                        self.load_problems.push(LoadProblem {
                            path: path.clone(),
                            message: note.into(),
                            fatal: false,
                        });
                    }
                    (stem.to_string(), plain, true)
                }
                Err(message) => {
                    self.load_problems.push(LoadProblem {
                        path,
                        message,
                        fatal: true,
                    });
                    return;
                }
            },
            None => (path, data, false),
        };
        let key = path.to_ascii_lowercase();
        if self.files.contains_key(&key) {
            self.load_problems.push(LoadProblem {
                path: path.clone(),
                message: "stored both compressed and uncompressed; using the later copy".into(),
                fatal: false,
            });
        }
        self.files.insert(
            key,
            JobFile {
                path,
                data,
                compressed,
            },
        );
    }

    /// A file by root-relative path, ignoring case.
    pub fn file(&self, path: &str) -> Option<&JobFile> {
        self.files.get(&path.to_ascii_lowercase())
    }

    /// Every file, in path order.
    pub fn files(&self) -> impl Iterator<Item = &JobFile> {
        self.files.values()
    }

    /// Lowercase names of the directories directly under `dir`.
    pub fn subdirs(&self, dir: &str) -> Vec<String> {
        let prefix = format!("{}/", dir.trim_end_matches('/').to_ascii_lowercase());
        let mut names: Vec<String> = self
            .files
            .keys()
            .filter_map(|key| key.strip_prefix(&prefix))
            .filter_map(|rest| rest.split_once('/').map(|(name, _)| name.to_string()))
            .collect();
        names.dedup();
        names
    }
}

fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    let mut path = path.as_str();
    loop {
        if let Some(rest) = path.strip_prefix("./") {
            path = rest;
        } else if let Some(rest) = path.strip_prefix('/') {
            path = rest;
        } else {
            break;
        }
    }
    path.to_string()
}

fn read_dir_tree(root: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("listing {}", dir.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                pending.push(path);
            } else if kind.is_file() {
                let relative = path.strip_prefix(root).expect("walked under root");
                let data =
                    fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
                out.push((relative.to_string_lossy().into_owned(), data));
            }
        }
    }
    Ok(out)
}

fn read_archive(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(b"PK\x05\x06") {
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
        let mut out = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let mut data = Vec::new();
            entry.read_to_end(&mut data)?;
            out.push((entry.name()?.into_owned(), data));
        }
        return Ok(out);
    }
    if bytes.starts_with(&[0x1f, 0x8b]) {
        let mut tar = Vec::new();
        flate2::read::MultiGzDecoder::new(bytes).read_to_end(&mut tar)?;
        return read_tar(&tar);
    }
    if bytes.starts_with(&[0x1f, 0x9d]) {
        let tar = compress::decompress(bytes).map_err(anyhow::Error::msg)?;
        return read_tar(&tar);
    }
    if bytes.get(257..262) == Some(b"ustar") {
        return read_tar(bytes);
    }
    bail!("not a directory, tar, gzip tar, compress tar or zip archive")
}

fn read_tar(bytes: &[u8]) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = tar::Archive::new(bytes);
    let mut out = Vec::new();
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?.to_string_lossy().into_owned();
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        out.push((path, data));
    }
    Ok(out)
}
