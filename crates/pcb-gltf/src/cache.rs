//! Content-addressed on-disk cache for tessellated and simplified STEP models.
//!
//! Each entry is keyed by `(FORMAT_VERSION, sha256(step_bytes), simplify_error)`
//! and stores the post-simplification, post-optimization per-material primitives
//! (or deterministic `Empty`/`Failed` outcome) plus key-independent warnings.
//! Entries are written atomically so concurrent exports never observe partial
//! files, and any corrupt or unreadable entry falls back to re-tessellation.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use atomicwrites::{AtomicFile, OverwriteBehavior};
use sha2::{Digest, Sha256};
use triangulate::colored_mesh::SurfaceMaterial;

use crate::mesh::Primitive;
use crate::models::ModelMaterial;

const MAGIC: &[u8; 8] = b"PCBGLTF\0";
const FORMAT_VERSION: u32 = 1;
const CACHE_SUBDIR: &str = "gltf-models-v1";
const HEADER_LEN: usize = 8 + 4 + 32 + 4 + 32;

const FLAG_OPACITY: u8 = 1 << 0;
const FLAG_DIFFUSE_STRENGTH: u8 = 1 << 1;
const FLAG_SPECULAR_COLOR: u8 = 1 << 2;
const FLAG_SPECULAR_STRENGTH: u8 = 1 << 3;
const FLAG_SHININESS: u8 = 1 << 4;
const ALL_SURFACE_FLAGS: u8 = FLAG_OPACITY
    | FLAG_DIFFUSE_STRENGTH
    | FLAG_SPECULAR_COLOR
    | FLAG_SPECULAR_STRENGTH
    | FLAG_SHININESS;

const OUTCOME_OK: u8 = 0;
const OUTCOME_EMPTY: u8 = 1;
const OUTCOME_FAILED: u8 = 2;

/// Configuration for the on-disk tessellated STEP model cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelCache {
    /// Do not read or write the disk cache.
    Disabled,
    /// Read and write cached models under this directory.
    Dir(PathBuf),
}

impl ModelCache {
    /// Environment variable overriding the default cache directory.
    /// Setting it to an empty value disables the cache.
    pub const ENV_VAR: &str = "PCB_GLTF_MODEL_CACHE_DIR";

    /// Resolve the cache configuration from [`Self::ENV_VAR`] or the user's
    /// cache directory (`<cache_dir>/pcb/gltf-models-v1`). Falls back to
    /// [`Self::Disabled`] when no cache directory can be determined.
    pub fn from_env() -> Self {
        if let Some(dir) = std::env::var_os(Self::ENV_VAR) {
            return if dir.is_empty() {
                Self::Disabled
            } else {
                Self::Dir(PathBuf::from(dir))
            };
        }
        default_cache_dir().map_or(Self::Disabled, Self::Dir)
    }

    /// Return the configured cache directory, if enabled.
    pub fn dir(&self) -> Option<&Path> {
        match self {
            Self::Disabled => None,
            Self::Dir(dir) => Some(dir),
        }
    }

    pub(crate) fn key(&self, step_bytes: &[u8], simplify_error: f32) -> Option<CacheKey> {
        self.dir()?;
        let simplify_error_bits = canonical_f32_bits(simplify_error)?;
        let step_sha256: [u8; 32] = Sha256::digest(step_bytes).into();
        Some(CacheKey {
            step_sha256,
            simplify_error_bits,
        })
    }

    pub(crate) fn read(&self, key: &CacheKey) -> Option<CachedStep> {
        let path = self.entry_path(key)?;
        let bytes = fs::read(path).ok()?;
        decode_entry(&bytes, key)
    }

    pub(crate) fn write(&self, key: &CacheKey, entry: &CachedStep) {
        let Some(path) = self.entry_path(key) else {
            return;
        };
        let Some(encoded) = encode_entry(key, entry) else {
            return;
        };
        if let Some(parent) = path.parent()
            && fs::create_dir_all(parent).is_err()
        {
            return;
        }
        let _ = AtomicFile::new(&path, OverwriteBehavior::AllowOverwrite)
            .write(|file| file.write_all(&encoded));
    }

    fn entry_path(&self, key: &CacheKey) -> Option<PathBuf> {
        let dir = self.dir()?;
        let sha_hex = hex::encode(key.step_sha256);
        Some(dir.join(&sha_hex[..2]).join(format!(
            "v{FORMAT_VERSION}_{sha_hex}_{:08x}.bin",
            key.simplify_error_bits
        )))
    }
}

impl Default for ModelCache {
    fn default() -> Self {
        Self::from_env()
    }
}

fn default_cache_dir() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("pcb").join(CACHE_SUBDIR))
}

fn canonical_f32_bits(value: f32) -> Option<u32> {
    value
        .is_finite()
        .then(|| if value == 0.0 { 0 } else { value.to_bits() })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CacheKey {
    pub(crate) step_sha256: [u8; 32],
    pub(crate) simplify_error_bits: u32,
}

/// Cached result of tessellating and simplifying one STEP payload.
/// `notes` omit the `"model {key}: "` prefix so entries can be shared across
/// boards that reference identical STEP bytes under different names.
pub(crate) struct CachedStep {
    pub(crate) notes: Vec<String>,
    pub(crate) outcome: CachedOutcome,
}

pub(crate) enum CachedOutcome {
    Ok(Vec<(ModelMaterial, Primitive)>),
    Empty,
    Failed(String),
}

fn encode_entry(key: &CacheKey, entry: &CachedStep) -> Option<Vec<u8>> {
    let mut buf = Vec::with_capacity(HEADER_LEN + estimate_payload_size(entry));
    buf.resize(HEADER_LEN, 0);

    write_u32(&mut buf, u32::try_from(entry.notes.len()).ok()?);
    for note in &entry.notes {
        write_str(&mut buf, note)?;
    }

    match &entry.outcome {
        CachedOutcome::Ok(primitives) => {
            buf.push(OUTCOME_OK);
            write_u32(&mut buf, u32::try_from(primitives.len()).ok()?);
            for (material, primitive) in primitives {
                let ModelMaterial { color, surface } = *material;
                for c in color {
                    buf.extend_from_slice(&c.to_le_bytes());
                }
                write_surface_material(&mut buf, surface);

                let Primitive {
                    positions,
                    normals,
                    indices,
                } = primitive;
                if positions.len() != normals.len() {
                    return None;
                }
                write_u32(&mut buf, u32::try_from(positions.len()).ok()?);
                write_u32(&mut buf, u32::try_from(indices.len()).ok()?);
                write_vec3_slice(&mut buf, positions);
                write_vec3_slice(&mut buf, normals);
                write_u32_slice(&mut buf, indices);
            }
        }
        CachedOutcome::Empty => {
            buf.push(OUTCOME_EMPTY);
        }
        CachedOutcome::Failed(message) => {
            buf.push(OUTCOME_FAILED);
            write_str(&mut buf, message)?;
        }
    }

    let payload_sha256: [u8; 32] = Sha256::digest(&buf[HEADER_LEN..]).into();
    buf[0..8].copy_from_slice(MAGIC);
    buf[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    buf[12..44].copy_from_slice(&key.step_sha256);
    buf[44..48].copy_from_slice(&key.simplify_error_bits.to_le_bytes());
    buf[48..80].copy_from_slice(&payload_sha256);
    Some(buf)
}

fn estimate_payload_size(entry: &CachedStep) -> usize {
    let notes: usize = entry.notes.iter().map(|n| 4 + n.len()).sum();
    let outcome = match &entry.outcome {
        CachedOutcome::Ok(primitives) => {
            5 + primitives
                .iter()
                .map(|(_, p)| 64 + p.positions.len() * 24 + p.indices.len() * 4)
                .sum::<usize>()
        }
        CachedOutcome::Empty => 1,
        CachedOutcome::Failed(msg) => 5 + msg.len(),
    };
    4 + notes + outcome
}

fn write_surface_material(buf: &mut Vec<u8>, surface: SurfaceMaterial) {
    let SurfaceMaterial {
        opacity,
        diffuse_strength,
        specular_color,
        specular_strength,
        shininess,
    } = surface;
    let mut flags = 0u8;
    if opacity.is_some() {
        flags |= FLAG_OPACITY;
    }
    if diffuse_strength.is_some() {
        flags |= FLAG_DIFFUSE_STRENGTH;
    }
    if specular_color.is_some() {
        flags |= FLAG_SPECULAR_COLOR;
    }
    if specular_strength.is_some() {
        flags |= FLAG_SPECULAR_STRENGTH;
    }
    if shininess.is_some() {
        flags |= FLAG_SHININESS;
    }
    buf.push(flags);
    if let Some(v) = opacity {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = diffuse_strength {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    if let Some([r, g, b]) = specular_color {
        buf.extend_from_slice(&r.to_le_bytes());
        buf.extend_from_slice(&g.to_le_bytes());
        buf.extend_from_slice(&b.to_le_bytes());
    }
    if let Some(v) = specular_strength {
        buf.extend_from_slice(&v.to_le_bytes());
    }
    if let Some(v) = shininess {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

fn write_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn write_str(buf: &mut Vec<u8>, value: &str) -> Option<()> {
    write_u32(buf, u32::try_from(value.len()).ok()?);
    buf.extend_from_slice(value.as_bytes());
    Some(())
}

fn write_vec3_slice(buf: &mut Vec<u8>, values: &[[f32; 3]]) {
    buf.reserve(values.len() * 12);
    for &[x, y, z] in values {
        buf.extend_from_slice(&x.to_le_bytes());
        buf.extend_from_slice(&y.to_le_bytes());
        buf.extend_from_slice(&z.to_le_bytes());
    }
}

fn write_u32_slice(buf: &mut Vec<u8>, values: &[u32]) {
    buf.reserve(values.len() * 4);
    for &v in values {
        buf.extend_from_slice(&v.to_le_bytes());
    }
}

fn decode_entry(bytes: &[u8], expected: &CacheKey) -> Option<CachedStep> {
    if bytes.len() < HEADER_LEN {
        return None;
    }
    if &bytes[0..8] != MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
    if version != FORMAT_VERSION {
        return None;
    }
    if bytes[12..44] != expected.step_sha256 {
        return None;
    }
    let error_bits = u32::from_le_bytes(bytes[44..48].try_into().ok()?);
    if error_bits != expected.simplify_error_bits {
        return None;
    }
    let payload = &bytes[HEADER_LEN..];
    let actual_checksum: [u8; 32] = Sha256::digest(payload).into();
    if actual_checksum != bytes[48..80] {
        return None;
    }

    let mut cursor = Cursor(payload);
    let notes_len = usize::try_from(cursor.read_u32()?).ok()?;
    // Each note requires at least a 4-byte length prefix.
    if notes_len.checked_mul(4)? > cursor.remaining() {
        return None;
    }
    let mut notes = Vec::with_capacity(notes_len);
    for _ in 0..notes_len {
        notes.push(cursor.read_str()?);
    }

    let outcome = match cursor.read_u8()? {
        OUTCOME_OK => {
            let primitives_len = usize::try_from(cursor.read_u32()?).ok()?;
            // Each primitive header is at least 16 (color) + 1 (flags) + 8 (counts) = 25 bytes.
            if primitives_len == 0 || primitives_len.checked_mul(25)? > cursor.remaining() {
                return None;
            }
            let mut primitives = Vec::with_capacity(primitives_len);
            for _ in 0..primitives_len {
                let color = [
                    cursor.read_f32()?,
                    cursor.read_f32()?,
                    cursor.read_f32()?,
                    cursor.read_f32()?,
                ];
                let surface = read_surface_material(&mut cursor)?;
                let vertex_count = usize::try_from(cursor.read_u32()?).ok()?;
                let index_count = usize::try_from(cursor.read_u32()?).ok()?;
                if vertex_count == 0 || index_count == 0 || !index_count.is_multiple_of(3) {
                    return None;
                }
                let pos_bytes = vertex_count.checked_mul(12)?;
                let norm_bytes = vertex_count.checked_mul(12)?;
                let idx_bytes = index_count.checked_mul(4)?;
                let total_bytes = pos_bytes.checked_add(norm_bytes)?.checked_add(idx_bytes)?;
                if total_bytes > cursor.remaining() {
                    return None;
                }
                let positions = cursor.read_vec3_vec(vertex_count)?;
                let normals = cursor.read_vec3_vec(vertex_count)?;
                let indices = cursor.read_u32_vec(index_count)?;
                if indices.iter().any(|&i| i as usize >= vertex_count) {
                    return None;
                }
                primitives.push((
                    ModelMaterial { color, surface },
                    Primitive {
                        positions,
                        normals,
                        indices,
                    },
                ));
            }
            CachedOutcome::Ok(primitives)
        }
        OUTCOME_EMPTY => CachedOutcome::Empty,
        OUTCOME_FAILED => CachedOutcome::Failed(cursor.read_str()?),
        _ => return None,
    };

    if cursor.remaining() != 0 {
        return None;
    }

    Some(CachedStep { notes, outcome })
}

fn read_surface_material(cursor: &mut Cursor<'_>) -> Option<SurfaceMaterial> {
    let flags = cursor.read_u8()?;
    if flags & !ALL_SURFACE_FLAGS != 0 {
        return None;
    }
    let opacity = if flags & FLAG_OPACITY != 0 {
        Some(cursor.read_f32()?)
    } else {
        None
    };
    let diffuse_strength = if flags & FLAG_DIFFUSE_STRENGTH != 0 {
        Some(cursor.read_f32()?)
    } else {
        None
    };
    let specular_color = if flags & FLAG_SPECULAR_COLOR != 0 {
        Some([cursor.read_f32()?, cursor.read_f32()?, cursor.read_f32()?])
    } else {
        None
    };
    let specular_strength = if flags & FLAG_SPECULAR_STRENGTH != 0 {
        Some(cursor.read_f32()?)
    } else {
        None
    };
    let shininess = if flags & FLAG_SHININESS != 0 {
        Some(cursor.read_f32()?)
    } else {
        None
    };
    Some(SurfaceMaterial {
        opacity,
        diffuse_strength,
        specular_color,
        specular_strength,
        shininess,
    })
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn remaining(&self) -> usize {
        self.0.len()
    }

    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn read_u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn read_u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn read_f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn read_str(&mut self) -> Option<String> {
        let len = usize::try_from(self.read_u32()?).ok()?;
        let bytes = self.take(len)?;
        std::str::from_utf8(bytes).ok().map(str::to_owned)
    }

    fn read_vec3_vec(&mut self, count: usize) -> Option<Vec<[f32; 3]>> {
        let bytes = self.take(count.checked_mul(12)?)?;
        let (chunks, _) = bytes.as_chunks::<12>();
        let mut out = Vec::with_capacity(count);
        for chunk in chunks {
            out.push([
                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]),
                f32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]),
                f32::from_le_bytes([chunk[8], chunk[9], chunk[10], chunk[11]]),
            ]);
        }
        Some(out)
    }

    fn read_u32_vec(&mut self, count: usize) -> Option<Vec<u32>> {
        let bytes = self.take(count.checked_mul(4)?)?;
        let (chunks, _) = bytes.as_chunks::<4>();
        let mut out = Vec::with_capacity(count);
        for chunk in chunks {
            out.push(u32::from_le_bytes(*chunk));
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_key() -> CacheKey {
        CacheKey {
            step_sha256: Sha256::digest(b"sample step payload").into(),
            simplify_error_bits: canonical_f32_bits(0.01).unwrap(),
        }
    }

    fn sample_ok_entry() -> CachedStep {
        CachedStep {
            notes: vec!["2 of 10 faces could not be tessellated".to_owned()],
            outcome: CachedOutcome::Ok(vec![
                (
                    ModelMaterial {
                        color: [0.5, 0.25, 0.125, 0.75],
                        surface: SurfaceMaterial {
                            opacity: Some(0.75),
                            diffuse_strength: Some(0.8),
                            specular_color: Some([1.0, 0.5, -0.0]),
                            specular_strength: Some(0.35),
                            shininess: Some(32.0),
                        },
                    },
                    Primitive {
                        positions: vec![[0.0, -0.0, 1.5], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
                        normals: vec![[0.0, 0.0, 1.0], [0.0, 0.0, 1.0], [0.0, 0.0, 1.0]],
                        indices: vec![0, 1, 2],
                    },
                ),
                (
                    ModelMaterial::color([1.0, 0.0, 0.0, 1.0]),
                    Primitive {
                        positions: vec![[0.0, 0.0, 0.0], [2.0, 0.0, 0.0], [0.0, 2.0, 0.0]],
                        normals: vec![[0.0, 0.0, -1.0], [0.0, 0.0, -1.0], [0.0, 0.0, -1.0]],
                        indices: vec![0, 2, 1],
                    },
                ),
            ]),
        }
    }

    #[test]
    fn roundtrip_preserves_exact_bits_and_outcomes() {
        let key = sample_key();
        let entry = sample_ok_entry();
        let encoded = encode_entry(&key, &entry).unwrap();
        let decoded = decode_entry(&encoded, &key).unwrap();
        assert_eq!(decoded.notes, entry.notes);
        let CachedOutcome::Ok(prims) = decoded.outcome else {
            panic!("expected Ok outcome");
        };
        assert_eq!(prims.len(), 2);
        let (mat0, prim0) = &prims[0];
        assert_eq!(mat0.color, [0.5, 0.25, 0.125, 0.75]);
        assert_eq!(mat0.surface.opacity, Some(0.75));
        assert_eq!(mat0.surface.diffuse_strength, Some(0.8));
        assert_eq!(
            mat0.surface.specular_color.unwrap().map(f32::to_bits),
            [1.0_f32, 0.5, -0.0].map(f32::to_bits)
        );
        assert_eq!(mat0.surface.specular_strength, Some(0.35));
        assert_eq!(mat0.surface.shininess, Some(32.0));
        assert_eq!(
            prim0.positions[0].map(f32::to_bits),
            [0.0_f32, -0.0, 1.5].map(f32::to_bits)
        );
        assert_eq!(prim0.indices, vec![0, 1, 2]);
        assert_eq!(prims[1].0.surface, SurfaceMaterial::default());

        let empty = CachedStep {
            notes: vec!["note".to_owned()],
            outcome: CachedOutcome::Empty,
        };
        let decoded_empty = decode_entry(&encode_entry(&key, &empty).unwrap(), &key).unwrap();
        assert_eq!(decoded_empty.notes, vec!["note"]);
        assert!(matches!(decoded_empty.outcome, CachedOutcome::Empty));

        let failed = CachedStep {
            notes: Vec::new(),
            outcome: CachedOutcome::Failed("bad step".to_owned()),
        };
        let decoded_failed = decode_entry(&encode_entry(&key, &failed).unwrap(), &key).unwrap();
        assert!(matches!(
            decoded_failed.outcome,
            CachedOutcome::Failed(ref msg) if msg == "bad step"
        ));
    }

    #[test]
    fn corrupt_entries_are_rejected() {
        let key = sample_key();
        let valid = encode_entry(&key, &sample_ok_entry()).unwrap();

        // Truncated header or payload.
        assert!(decode_entry(&valid[..10], &key).is_none());
        assert!(decode_entry(&valid[..valid.len() - 1], &key).is_none());

        // Bad magic.
        let mut bad_magic = valid.clone();
        bad_magic[0] ^= 0xff;
        assert!(decode_entry(&bad_magic, &key).is_none());

        // Wrong format version.
        let mut bad_version = valid.clone();
        bad_version[8..12].copy_from_slice(&(FORMAT_VERSION + 1).to_le_bytes());
        assert!(decode_entry(&bad_version, &key).is_none());

        // Mismatched STEP sha256 or simplify_error.
        let mut wrong_sha = key;
        wrong_sha.step_sha256[0] ^= 1;
        assert!(decode_entry(&valid, &wrong_sha).is_none());
        let mut wrong_err = key;
        wrong_err.simplify_error_bits = canonical_f32_bits(0.02).unwrap();
        assert!(decode_entry(&valid, &wrong_err).is_none());

        // Bit flip in payload fails checksum.
        let mut flipped = valid.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(decode_entry(&flipped, &key).is_none());

        // Trailing bytes (even with matching checksum) are rejected.
        let mut trailing = valid.clone();
        trailing.push(0);
        let checksum: [u8; 32] = Sha256::digest(&trailing[HEADER_LEN..]).into();
        trailing[48..80].copy_from_slice(&checksum);
        assert!(decode_entry(&trailing, &key).is_none());

        // Maliciously valid-checksum payload with out-of-bounds index is rejected.
        let mut oob = sample_ok_entry();
        if let CachedOutcome::Ok(ref mut prims) = oob.outcome {
            prims[0].1.indices[2] = 99;
        }
        let encoded_oob = encode_entry(&key, &oob).unwrap();
        assert!(decode_entry(&encoded_oob, &key).is_none());

        // Maliciously valid-checksum payload with huge count does not OOM.
        let mut huge = vec![0u8; HEADER_LEN + 8];
        huge[0..8].copy_from_slice(MAGIC);
        huge[8..12].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        huge[12..44].copy_from_slice(&key.step_sha256);
        huge[44..48].copy_from_slice(&key.simplify_error_bits.to_le_bytes());
        huge[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        let checksum: [u8; 32] = Sha256::digest(&huge[HEADER_LEN..]).into();
        huge[48..80].copy_from_slice(&checksum);
        assert!(decode_entry(&huge, &key).is_none());
    }

    #[test]
    fn canonical_error_bits_normalizes_signed_zero_and_rejects_non_finite() {
        assert_eq!(canonical_f32_bits(0.0), Some(0));
        assert_eq!(canonical_f32_bits(-0.0), Some(0));
        assert_eq!(canonical_f32_bits(f32::NAN), None);
        assert_eq!(canonical_f32_bits(f32::INFINITY), None);
        assert_eq!(canonical_f32_bits(f32::NEG_INFINITY), None);
        assert_ne!(canonical_f32_bits(0.01), canonical_f32_bits(0.005));
    }

    #[test]
    fn disk_cache_write_read_and_unwritable_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let cache = ModelCache::Dir(dir.path().to_path_buf());
        let key = cache.key(b"step data", 0.01).unwrap();
        assert!(cache.read(&key).is_none());

        cache.write(&key, &sample_ok_entry());
        let loaded = cache.read(&key).unwrap();
        assert_eq!(loaded.notes, vec!["2 of 10 faces could not be tessellated"]);
        assert!(matches!(loaded.outcome, CachedOutcome::Ok(ref p) if p.len() == 2));

        // Corrupt the on-disk file; read returns None and a subsequent write repairs it.
        let entry_path = cache.entry_path(&key).unwrap();
        fs::write(&entry_path, b"corrupted").unwrap();
        assert!(cache.read(&key).is_none());
        cache.write(&key, &sample_ok_entry());
        assert!(cache.read(&key).is_some());

        // Cache path pointing to a regular file fails gracefully without panicking.
        let file_path = dir.path().join("not-a-dir");
        fs::write(&file_path, b"blocker").unwrap();
        let broken = ModelCache::Dir(file_path);
        broken.write(&key, &sample_ok_entry());
        assert!(broken.read(&key).is_none());
    }
}
