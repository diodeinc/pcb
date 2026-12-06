//! Content-addressed disk cache for tessellated and simplified STEP models.

use std::fs;
use std::io::Write;
use std::path::PathBuf;

use atomicwrites::{AtomicFile, OverwriteBehavior};
use sha2::{Digest, Sha256};
use triangulate::colored_mesh::SurfaceMaterial;

use crate::mesh::Primitive;
use crate::models::ModelMaterial;

const MAGIC: &[u8; 8] = b"PCBGLTF\0";
const FORMAT_VERSION: u32 = 2;
const CACHE_SUBDIR: &str = "gltf-models-v1";
const ENV_VAR: &str = "PCB_GLTF_MODEL_CACHE_DIR";
const DIGEST_LEN: usize = 32;

const OUTCOME_OK: u8 = 0;
const OUTCOME_EMPTY: u8 = 1;
const OUTCOME_FAILED: u8 = 2;

/// On-disk cache configuration for tessellated STEP models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelCache {
    Disabled,
    Dir(PathBuf),
}

impl ModelCache {
    /// Resolve from `PCB_GLTF_MODEL_CACHE_DIR` (empty disables) or the user cache dir.
    pub fn from_env() -> Self {
        if let Some(dir) = std::env::var_os(ENV_VAR) {
            return if dir.is_empty() {
                Self::Disabled
            } else {
                Self::Dir(PathBuf::from(dir))
            };
        }
        dirs::cache_dir()
            .map(|dir| Self::Dir(dir.join("pcb").join(CACHE_SUBDIR)))
            .unwrap_or(Self::Disabled)
    }

    pub(crate) fn get_or_insert(
        &self,
        step_bytes: &[u8],
        simplify_error: f32,
        compute: impl FnOnce() -> CachedStep,
    ) -> CachedStep {
        let Self::Dir(dir) = self else {
            return compute();
        };
        let Some(error_bits) = canonical_f32_bits(simplify_error) else {
            return compute();
        };
        let key = CacheKey {
            step_sha256: Sha256::digest(step_bytes).into(),
            error_bits,
        };
        let sha_hex = hex::encode(key.step_sha256);
        let path = dir.join(&sha_hex[..2]).join(format!(
            "v{FORMAT_VERSION}_{sha_hex}_{:08x}.bin",
            key.error_bits
        ));
        if let Ok(bytes) = fs::read(&path)
            && let Some(hit) = decode(&bytes, &key)
        {
            return hit;
        }
        let entry = compute();
        if let Some(encoded) = encode(&key, &entry)
            && path.parent().is_none_or(|p| fs::create_dir_all(p).is_ok())
        {
            let _ = AtomicFile::new(&path, OverwriteBehavior::AllowOverwrite)
                .write(|file| file.write_all(&encoded));
        }
        entry
    }
}

#[derive(Clone, Copy)]
struct CacheKey {
    step_sha256: [u8; 32],
    error_bits: u32,
}

/// Key-independent tessellation result (`notes` omit the `"model {key}: "` prefix).
pub(crate) struct CachedStep {
    pub(crate) notes: Vec<String>,
    pub(crate) outcome: CachedOutcome,
}

pub(crate) enum CachedOutcome {
    Ok(Vec<(ModelMaterial, Primitive)>),
    Empty,
    Failed(String),
}

fn canonical_f32_bits(value: f32) -> Option<u32> {
    value
        .is_finite()
        .then(|| if value == 0.0 { 0 } else { value.to_bits() })
}

fn entry_digest(key: &CacheKey, payload: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(MAGIC);
    hasher.update(FORMAT_VERSION.to_le_bytes());
    hasher.update(key.step_sha256);
    hasher.update(key.error_bits.to_le_bytes());
    hasher.update(payload);
    hasher.finalize().into()
}

fn encode(key: &CacheKey, entry: &CachedStep) -> Option<Vec<u8>> {
    let mut buf = vec![0u8; DIGEST_LEN];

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
                let SurfaceMaterial {
                    opacity,
                    diffuse_strength,
                    specular_color,
                    specular_strength,
                    shininess,
                } = surface;
                write_opt_f32(&mut buf, opacity);
                write_opt_f32(&mut buf, diffuse_strength);
                match specular_color {
                    Some([r, g, b]) => {
                        buf.push(1);
                        for c in [r, g, b] {
                            buf.extend_from_slice(&c.to_le_bytes());
                        }
                    }
                    None => buf.push(0),
                }
                write_opt_f32(&mut buf, specular_strength);
                write_opt_f32(&mut buf, shininess);

                let Primitive {
                    positions,
                    normals,
                    net_ids: _,
                    indices,
                } = primitive;
                if positions.len() != normals.len() {
                    return None;
                }
                write_u32(&mut buf, u32::try_from(positions.len()).ok()?);
                write_u32(&mut buf, u32::try_from(indices.len()).ok()?);
                buf.reserve(positions.len() * 24 + indices.len() * 4);
                for vecs in [positions, normals] {
                    for &[x, y, z] in vecs {
                        buf.extend_from_slice(&x.to_le_bytes());
                        buf.extend_from_slice(&y.to_le_bytes());
                        buf.extend_from_slice(&z.to_le_bytes());
                    }
                }
                for &i in indices {
                    write_u32(&mut buf, i);
                }
            }
        }
        CachedOutcome::Empty => buf.push(OUTCOME_EMPTY),
        CachedOutcome::Failed(msg) => {
            buf.push(OUTCOME_FAILED);
            write_str(&mut buf, msg)?;
        }
    }

    let digest = entry_digest(key, &buf[DIGEST_LEN..]);
    buf[..DIGEST_LEN].copy_from_slice(&digest);
    Some(buf)
}

fn decode(bytes: &[u8], key: &CacheKey) -> Option<CachedStep> {
    let (stored, payload) = bytes.split_at_checked(DIGEST_LEN)?;
    if entry_digest(key, payload).as_slice() != stored {
        return None;
    }

    let mut cur = Cursor(payload);
    let notes_len = usize::try_from(cur.u32()?).ok()?;
    let mut notes = Vec::new();
    for _ in 0..notes_len {
        notes.push(cur.str()?);
    }

    let outcome = match cur.u8()? {
        OUTCOME_OK => {
            let count = usize::try_from(cur.u32()?).ok()?;
            if count == 0 {
                return None;
            }
            let mut primitives = Vec::new();
            for _ in 0..count {
                let color = [cur.f32()?, cur.f32()?, cur.f32()?, cur.f32()?];
                let surface = SurfaceMaterial {
                    opacity: cur.opt_f32()?,
                    diffuse_strength: cur.opt_f32()?,
                    specular_color: match cur.u8()? {
                        0 => None,
                        1 => Some([cur.f32()?, cur.f32()?, cur.f32()?]),
                        _ => return None,
                    },
                    specular_strength: cur.opt_f32()?,
                    shininess: cur.opt_f32()?,
                };
                let verts = usize::try_from(cur.u32()?).ok()?;
                let idxs = usize::try_from(cur.u32()?).ok()?;
                if verts == 0 || idxs == 0 || !idxs.is_multiple_of(3) {
                    return None;
                }
                let positions = cur.vec3s(verts)?;
                let normals = cur.vec3s(verts)?;
                let indices = cur.u32s(idxs)?;
                if indices.iter().any(|&i| i as usize >= verts) {
                    return None;
                }
                primitives.push((
                    ModelMaterial { color, surface },
                    Primitive {
                        positions,
                        normals,
                        net_ids: Vec::new(),
                        indices,
                    },
                ));
            }
            CachedOutcome::Ok(primitives)
        }
        OUTCOME_EMPTY => CachedOutcome::Empty,
        OUTCOME_FAILED => CachedOutcome::Failed(cur.str()?),
        _ => return None,
    };

    cur.0.is_empty().then_some(CachedStep { notes, outcome })
}

fn write_u32(buf: &mut Vec<u8>, value: u32) {
    buf.extend_from_slice(&value.to_le_bytes());
}

fn write_opt_f32(buf: &mut Vec<u8>, value: Option<f32>) {
    match value {
        Some(v) => {
            buf.push(1);
            buf.extend_from_slice(&v.to_le_bytes());
        }
        None => buf.push(0),
    }
}

fn write_str(buf: &mut Vec<u8>, value: &str) -> Option<()> {
    write_u32(buf, u32::try_from(value.len()).ok()?);
    buf.extend_from_slice(value.as_bytes());
    Some(())
}

struct Cursor<'a>(&'a [u8]);

impl<'a> Cursor<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        let (head, tail) = self.0.split_at_checked(len)?;
        self.0 = tail;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn f32(&mut self) -> Option<f32> {
        Some(f32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn opt_f32(&mut self) -> Option<Option<f32>> {
        match self.u8()? {
            0 => Some(None),
            1 => Some(Some(self.f32()?)),
            _ => None,
        }
    }

    fn str(&mut self) -> Option<String> {
        let len = usize::try_from(self.u32()?).ok()?;
        std::str::from_utf8(self.take(len)?).ok().map(str::to_owned)
    }

    fn vec3s(&mut self, count: usize) -> Option<Vec<[f32; 3]>> {
        let (chunks, _) = self.take(count.checked_mul(12)?)?.as_chunks::<12>();
        Some(
            chunks
                .iter()
                .map(|c| {
                    [
                        f32::from_le_bytes([c[0], c[1], c[2], c[3]]),
                        f32::from_le_bytes([c[4], c[5], c[6], c[7]]),
                        f32::from_le_bytes([c[8], c[9], c[10], c[11]]),
                    ]
                })
                .collect(),
        )
    }

    fn u32s(&mut self, count: usize) -> Option<Vec<u32>> {
        let (chunks, _) = self.take(count.checked_mul(4)?)?.as_chunks::<4>();
        Some(chunks.iter().map(|c| u32::from_le_bytes(*c)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_and_rejects_corruption() {
        let key = CacheKey {
            step_sha256: Sha256::digest(b"sample").into(),
            error_bits: canonical_f32_bits(0.01).unwrap(),
        };
        assert_eq!(canonical_f32_bits(-0.0), Some(0));
        assert_eq!(canonical_f32_bits(f32::NAN), None);

        let entry = CachedStep {
            notes: vec!["2 of 10 faces could not be tessellated".to_owned()],
            outcome: CachedOutcome::Ok(vec![(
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
                    normals: vec![[0.0, 0.0, 1.0]; 3],
                    net_ids: Vec::new(),
                    indices: vec![0, 1, 2],
                },
            )]),
        };

        let encoded = encode(&key, &entry).unwrap();
        let decoded = decode(&encoded, &key).unwrap();
        assert_eq!(decoded.notes, entry.notes);
        let CachedOutcome::Ok(prims) = decoded.outcome else {
            panic!("expected Ok");
        };
        assert_eq!(
            prims[0].0.surface.specular_color.unwrap().map(f32::to_bits),
            [1.0_f32, 0.5, -0.0].map(f32::to_bits)
        );
        assert_eq!(
            prims[0].1.positions[0].map(f32::to_bits),
            [0.0_f32, -0.0, 1.5].map(f32::to_bits)
        );

        let empty = CachedStep {
            notes: Vec::new(),
            outcome: CachedOutcome::Empty,
        };
        assert!(matches!(
            decode(&encode(&key, &empty).unwrap(), &key)
                .unwrap()
                .outcome,
            CachedOutcome::Empty
        ));

        let failed = CachedStep {
            notes: Vec::new(),
            outcome: CachedOutcome::Failed("bad".to_owned()),
        };
        assert!(matches!(
            decode(&encode(&key, &failed).unwrap(), &key).unwrap().outcome,
            CachedOutcome::Failed(ref msg) if msg == "bad"
        ));

        // Truncated, flipped, mismatched key, trailing bytes, or OOB index all fail.
        assert!(decode(&encoded[..10], &key).is_none());
        assert!(decode(&encoded[..encoded.len() - 1], &key).is_none());

        let mut flipped = encoded.clone();
        *flipped.last_mut().unwrap() ^= 1;
        assert!(decode(&flipped, &key).is_none());

        let wrong_err = CacheKey {
            error_bits: canonical_f32_bits(0.02).unwrap(),
            ..key
        };
        assert!(decode(&encoded, &wrong_err).is_none());

        let mut trailing = encoded.clone();
        trailing.push(0);
        let digest = entry_digest(&key, &trailing[DIGEST_LEN..]);
        trailing[..DIGEST_LEN].copy_from_slice(&digest);
        assert!(decode(&trailing, &key).is_none());

        let mut oob = entry;
        if let CachedOutcome::Ok(ref mut prims) = oob.outcome {
            prims[0].1.indices[2] = 99;
        }
        assert!(decode(&encode(&key, &oob).unwrap(), &key).is_none());
    }
}
