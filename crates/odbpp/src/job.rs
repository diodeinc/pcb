//! Loading product models from directories and archives into memory.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

use anyhow::{Context, Result, bail};

use crate::compress;

const MAX_FILE_BYTES: usize = 256 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 1024 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 100_000;

fn read_capped(reader: &mut impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut out)?;
    if out.len() > limit {
        bail!("entry exceeds {limit} bytes");
    }
    Ok(out)
}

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
        let mut archive = zip::ZipArchive::new(Cursor::new(data)).map_err(|e| e.to_string())?;
        if archive.len() != 1 {
            return Err(format!("zip data with {} members", archive.len()));
        }
        let mut entry = archive.by_index(0).map_err(|e| e.to_string())?;
        let plain = read_capped(&mut entry, MAX_FILE_BYTES).map_err(|e| e.to_string())?;
        return Ok((plain, Some("is a zip archive; .Z files use UNIX compress")));
    }
    if data.starts_with(&[0x1f, 0x8b]) {
        let mut gz = flate2::read::MultiGzDecoder::new(data);
        let plain = read_capped(&mut gz, MAX_FILE_BYTES).map_err(|e| e.to_string())?;
        return Ok((plain, Some("is gzip data; .Z files use UNIX compress")));
    }
    compress::decompress(data, MAX_FILE_BYTES).map(|plain| (plain, None))
}

impl Job {
    /// Every product model in a directory tree, a tar, gzip tar, or zip
    /// archive. An input holding several models yields each.
    pub fn load(path: &Path) -> Result<Vec<Job>> {
        let label = path.display().to_string();
        let entries = if path.is_dir() {
            read_dir_tree(path)?
        } else {
            read_archive_file(path).with_context(|| format!("reading archive {label}"))?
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
                let stem = lower.strip_suffix(".z").unwrap_or(&lower);
                if stem == "matrix/matrix" {
                    Some(String::new())
                } else {
                    stem.strip_suffix("/matrix/matrix")
                        .map(|root| path[..root.len() + 1].to_string())
                }
            })
            .collect();
        roots.sort_by(|a, b| {
            b.len()
                .cmp(&a.len())
                .then_with(|| a.to_ascii_lowercase().cmp(&b.to_ascii_lowercase()))
        });
        roots.dedup_by(|a, b| a.eq_ignore_ascii_case(b));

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
        let stem = path
            .len()
            .checked_sub(2)
            .filter(|&at| path.get(at..).is_some_and(|z| z.eq_ignore_ascii_case(".z")))
            .map(|at| &path[..at]);
        let (path, data, compressed) = match stem {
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
        if let Some(existing) = self.files.get(&key) {
            let message = if compressed != existing.compressed {
                "stored both compressed and uncompressed; using the later copy".into()
            } else if existing.path != path {
                format!(
                    "case-colliding path with `{}`; using the later copy",
                    existing.path
                )
            } else {
                "duplicate path; using the later copy".into()
            };
            self.load_problems.push(LoadProblem {
                path: path.clone(),
                message,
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

fn read_archive_file(path: &Path) -> Result<Vec<(String, Vec<u8>)>> {
    let mut file = File::open(path)?;
    let mut head = [0u8; 512];
    let n = read_head(&mut file, &mut head)?;
    let head = &head[..n];
    file.seek(SeekFrom::Start(0))?;

    if head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06") {
        let mut archive = zip::ZipArchive::new(BufReader::new(file))?;
        if archive.len() > MAX_ARCHIVE_ENTRIES {
            bail!("archive exceeds {MAX_ARCHIVE_ENTRIES} entries");
        }
        let mut out = Vec::with_capacity(archive.len());
        let mut total = 0usize;
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            if entry.is_dir() {
                continue;
            }
            let data = read_capped(&mut entry, MAX_FILE_BYTES)?;
            total = total.saturating_add(data.len());
            if total > MAX_ARCHIVE_BYTES {
                bail!("archive exceeds {MAX_ARCHIVE_BYTES} bytes");
            }
            out.push((entry.name()?.into_owned(), data));
        }
        return Ok(out);
    }
    if head.starts_with(&[0x1f, 0x8b]) {
        let mut gz = flate2::read::MultiGzDecoder::new(BufReader::new(file));
        let entries = read_tar(&mut gz)?;
        // Drain trailing gzip bytes so truncated archives fail the CRC/ISIZE check.
        let mut sink = io::sink();
        if io::copy(&mut (&mut gz).take(MAX_ARCHIVE_BYTES as u64 + 1), &mut sink)?
            > MAX_ARCHIVE_BYTES as u64
        {
            bail!("archive exceeds {MAX_ARCHIVE_BYTES} bytes");
        }
        return Ok(entries);
    }
    if head.starts_with(&[0x1f, 0x9d]) {
        let bytes = read_capped(&mut file, MAX_ARCHIVE_BYTES)?;
        let tar = compress::decompress(&bytes, MAX_ARCHIVE_BYTES).map_err(anyhow::Error::msg)?;
        return read_tar(Cursor::new(&tar));
    }
    if head.get(257..262) == Some(b"ustar") {
        return read_tar(BufReader::new(file));
    }
    bail!("not a directory, tar, gzip tar, compress tar or zip archive")
}

fn read_head(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut read = 0;
    while read < buf.len() {
        let n = file.read(&mut buf[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    Ok(read)
}

fn read_tar<R: Read>(reader: R) -> Result<Vec<(String, Vec<u8>)>> {
    let mut archive = tar::Archive::new(reader);
    let mut out = Vec::new();
    let mut total = 0usize;
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        if out.len() >= MAX_ARCHIVE_ENTRIES {
            bail!("archive exceeds {MAX_ARCHIVE_ENTRIES} entries");
        }
        let path = entry.path()?.to_string_lossy().into_owned();
        let data = read_capped(&mut entry, MAX_FILE_BYTES)?;
        total = total.saturating_add(data.len());
        if total > MAX_ARCHIVE_BYTES {
            bail!("archive exceeds {MAX_ARCHIVE_BYTES} bytes");
        }
        out.push((path, data));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn multi_model_nested_roots_and_case_dedup() {
        let jobs = Job::from_files(
            "test",
            [
                ("a/matrix/matrix".into(), b"STEP { NAME=a }".to_vec()),
                ("A/matrix/matrix".into(), b"STEP { NAME=a2 }".to_vec()),
                ("b/matrix/matrix".into(), b"STEP { NAME=b }".to_vec()),
                ("a/sub/matrix/matrix.Z".into(), b"compressed".to_vec()),
                ("a/sub/misc/info".into(), b"UNITS=MM".to_vec()),
            ],
        );
        let sources: Vec<&str> = jobs.iter().map(|j| j.source.as_str()).collect();
        assert_eq!(sources, vec!["test:a", "test:a/sub", "test:b"]);
        assert!(jobs[1].file("misc/info").is_some());
    }

    #[test]
    fn case_collision_and_duplicate_warnings_are_distinct() {
        let jobs = Job::from_files(
            "test",
            [
                ("matrix/matrix".into(), b"a".to_vec()),
                ("MATRIX/matrix".into(), b"b".to_vec()),
                ("misc/info".into(), b"c".to_vec()),
                ("misc/info".into(), b"d".to_vec()),
            ],
        );
        let msgs: Vec<&str> = jobs[0]
            .load_problems
            .iter()
            .map(|p| p.message.as_str())
            .collect();
        assert!(
            msgs.iter().any(|m| m.contains("case-colliding")),
            "{msgs:?}"
        );
        assert!(
            msgs.iter().any(|m| m.contains("duplicate path")),
            "{msgs:?}"
        );
    }

    #[test]
    fn truncated_tgz_fails_on_trailer_check() {
        let mut tar_bytes = Vec::new();
        {
            let mut builder = tar::Builder::new(&mut tar_bytes);
            let data = b"STEP { NAME=pcb }\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_cksum();
            builder
                .append_data(&mut header, "matrix/matrix", &data[..])
                .unwrap();
            builder.finish().unwrap();
        }
        let mut gz_bytes = Vec::new();
        {
            let mut enc =
                flate2::write::GzEncoder::new(&mut gz_bytes, flate2::Compression::default());
            enc.write_all(&tar_bytes).unwrap();
            enc.finish().unwrap();
        }
        // Chop the 8-byte gzip CRC/ISIZE trailer.
        gz_bytes.truncate(gz_bytes.len() - 4);
        let tmp = std::env::temp_dir().join(format!("odbpp-trunc-{}.tgz", std::process::id()));
        fs::write(&tmp, &gz_bytes).unwrap();
        let err = Job::load(&tmp).unwrap_err();
        let _ = fs::remove_file(&tmp);
        assert!(err.to_string().contains("reading archive"), "{err:#}");
    }

    #[test]
    fn read_capped_rejects_oversized_stream() {
        let mut src = io::repeat(0u8);
        let err = read_capped(&mut src, 1024).unwrap_err();
        assert!(err.to_string().contains("exceeds 1024 bytes"), "{err}");
    }
}
