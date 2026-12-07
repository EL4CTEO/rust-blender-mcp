//! Registry of the files written through this server (renders, exports,
//! bakes, saves, recovery copies): where each is, its size and SHA-256, its
//! pixel size for images, the scene revision it came from and the job that
//! made it. Kept as one JSON file per artifact, so it outlives the server,
//! and verified later by hashing and decoding the file again.

use crate::sha256;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Records kept; the oldest are forgotten (the files themselves stay).
const KEPT: usize = 1000;
/// Files up to this size are hashed before the call returns; larger ones
/// in the background.
const HASH_INLINE: u64 = 64 << 20;

static SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Artifact {
    pub id: String,
    /// render, export, bake, save or recovery.
    pub kind: String,
    pub path: String,
    pub bytes: u64,
    pub sha256: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub source_revision: Option<u64>,
    #[serde(default)]
    pub job_id: Option<String>,
    pub created_unix_ms: u64,
}

pub struct Artifacts {
    dir: PathBuf,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Width and height of a PNG or JPEG, read from its header.
pub fn image_size(path: &Path) -> Option<(u32, u32)> {
    image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()
}

/// Whether a file is what its extension says, as far as this server can
/// tell: images are decoded in full, .blend and .glb files have their magic
/// checked. None when the format is not one it can check.
pub fn decode_check(path: &Path) -> Option<Result<String, String>> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let head = |n: usize| -> Result<Vec<u8>, String> {
        use std::io::Read;
        let mut buf = vec![0u8; n];
        let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let got = f.read(&mut buf).map_err(|e| e.to_string())?;
        buf.truncate(got);
        Ok(buf)
    };
    Some(match ext.as_str() {
        "png" | "jpg" | "jpeg" => image::ImageReader::open(path)
            .map_err(|e| e.to_string())
            .and_then(|r| r.with_guessed_format().map_err(|e| e.to_string()))
            .and_then(|r| r.decode().map_err(|e| e.to_string()))
            .map(|img| format!("decoded {}x{} image", img.width(), img.height())),
        "blend" => head(12).and_then(|h| {
            if h.starts_with(b"BLENDER") {
                Ok("BLENDER header".into())
            } else if h.starts_with(&[0x28, 0xb5, 0x2f, 0xfd]) {
                Ok("zstd-compressed .blend".into())
            } else if h.starts_with(&[0x1f, 0x8b]) {
                Ok("gzip-compressed .blend".into())
            } else {
                Err(format!("not a .blend header (first bytes {h:02x?})"))
            }
        }),
        "glb" => head(4).and_then(|h| {
            if h == b"glTF" {
                Ok("glTF binary header".into())
            } else {
                Err("not a glTF binary header".into())
            }
        }),
        _ => return None,
    })
}

impl Artifacts {
    pub fn open(dir: PathBuf) -> Arc<Self> {
        Arc::new(Self { dir })
    }

    fn file_of(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn write(&self, a: &Artifact) {
        let _ = std::fs::create_dir_all(&self.dir);
        let path = self.file_of(&a.id);
        let tmp = path.with_extension(format!("tmp{}", std::process::id()));
        if let Ok(bytes) = serde_json::to_vec_pretty(a)
            && std::fs::write(&tmp, bytes).is_ok()
        {
            let _ = std::fs::rename(&tmp, &path);
        }
    }

    /// Records a written file. A known SHA-256 (the bridge computed one) is
    /// taken as it is; otherwise small files are hashed now and large ones
    /// in the background. None when the file is not on this machine.
    pub fn record(
        self: &Arc<Self>,
        kind: &str,
        path: &str,
        sha256: Option<String>,
        source_revision: Option<u64>,
        job_id: Option<&str>,
        size: Option<(u32, u32)>,
    ) -> Option<Artifact> {
        let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
        let created = now_ms();
        let id = format!(
            "art-{created}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let dims = size.or_else(|| image_size(Path::new(path)));
        let mut a = Artifact {
            id,
            kind: kind.into(),
            path: path.into(),
            bytes: meta.len(),
            sha256,
            width: dims.map(|d| d.0),
            height: dims.map(|d| d.1),
            source_revision,
            job_id: job_id.map(String::from),
            created_unix_ms: created,
        };
        if a.sha256.is_none() && a.bytes <= HASH_INLINE {
            a.sha256 = sha256::file(Path::new(path)).ok().map(|(_, h)| h);
        }
        self.write(&a);
        if a.sha256.is_none() {
            let (me, pending) = (self.clone(), a.clone());
            std::thread::spawn(move || {
                if let Ok((bytes, hash)) = sha256::file(Path::new(&pending.path)) {
                    me.write(&Artifact {
                        bytes,
                        sha256: Some(hash),
                        ..pending
                    });
                }
            });
        }
        self.prune();
        Some(a)
    }

    pub fn get(&self, id: &str) -> Option<Artifact> {
        let bytes = std::fs::read(self.file_of(id)).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    /// The newest artifacts first.
    pub fn list(&self, limit: usize) -> Vec<Artifact> {
        let mut all: Vec<Artifact> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
            .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
            .collect();
        all.sort_by_key(|a: &Artifact| std::cmp::Reverse(a.created_unix_ms));
        all.truncate(limit);
        all
    }

    fn prune(&self) {
        let mut files: Vec<(SystemTime, PathBuf)> = std::fs::read_dir(&self.dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
            .collect();
        if files.len() <= KEPT {
            return;
        }
        files.sort();
        let excess = files.len() - KEPT;
        for (_, p) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Hashes and decodes the file again and compares with the record. A
    /// record without a hash yet gets the one computed now.
    pub fn verify(&self, id: &str) -> anyhow::Result<(String, Value)> {
        let mut a = self
            .get(id)
            .ok_or_else(|| anyhow::anyhow!("unknown artifact '{id}'"))?;
        let path = Path::new(&a.path);
        let mut checks = serde_json::Map::new();
        let mut lines = Vec::new();
        let hashed = sha256::file(path);
        let ok = match hashed {
            Err(e) => {
                checks.insert("exists".into(), json!(false));
                lines.push(format!("cannot read {}: {e}", a.path));
                false
            }
            Ok((bytes, hash)) => {
                checks.insert("exists".into(), json!(true));
                let size_ok = bytes == a.bytes;
                checks.insert("size".into(), json!(size_ok));
                lines.push(format!(
                    "size {bytes} bytes ({})",
                    if size_ok {
                        "as recorded".to_string()
                    } else {
                        format!("recorded {}", a.bytes)
                    }
                ));
                let hash_ok = match &a.sha256 {
                    Some(recorded) => {
                        let same = *recorded == hash;
                        lines.push(format!(
                            "sha256 {hash} ({})",
                            if same { "as recorded" } else { "CHANGED" }
                        ));
                        same
                    }
                    None => {
                        lines.push(format!("sha256 {hash} (recorded now: there was none yet)"));
                        a.sha256 = Some(hash.clone());
                        a.bytes = bytes;
                        self.write(&a);
                        true
                    }
                };
                checks.insert("sha256".into(), json!(hash_ok));
                let decoded = match decode_check(path) {
                    None => {
                        lines.push("decode: not checked for this format".into());
                        Value::Null
                    }
                    Some(Ok(what)) => {
                        lines.push(format!("decode: {what}"));
                        json!(true)
                    }
                    Some(Err(e)) => {
                        lines.push(format!("decode FAILED: {e}"));
                        json!(false)
                    }
                };
                let decode_ok = decoded != json!(false);
                checks.insert("decode".into(), decoded);
                size_ok && hash_ok && decode_ok
            }
        };
        let text = format!(
            "Artifact {} ({}, {}): {}\n{}",
            a.id,
            a.kind,
            a.path,
            if ok { "VERIFIED" } else { "FAILED" },
            lines.join("\n")
        );
        let mut data = serde_json::to_value(&a)?;
        data["verified"] = json!(ok);
        data["checks"] = Value::Object(checks);
        Ok((text, data))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_hash_and_verify_a_written_png() {
        let dir =
            std::env::temp_dir().join(format!("bmcp_art_{}_{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let png = dir.join("a.png");
        image::RgbImage::from_pixel(5, 3, image::Rgb([200, 10, 10]))
            .save(&png)
            .unwrap();
        let reg = Artifacts::open(dir.join("reg"));
        let a = reg
            .record(
                "render",
                png.to_str().unwrap(),
                None,
                Some(4),
                Some("render-x"),
                None,
            )
            .unwrap();
        assert_eq!((a.width, a.height), (Some(5), Some(3)));
        assert_eq!(a.sha256.as_deref().map(str::len), Some(64));
        assert_eq!(reg.get(&a.id), Some(a.clone()));
        assert_eq!(reg.list(10)[0].id, a.id);
        let (_, data) = reg.verify(&a.id).unwrap();
        assert_eq!(data["verified"], true, "{data}");
        assert_eq!(data["checks"]["decode"], true);
        // A changed file fails its check; a missing file fails too.
        std::fs::write(&png, b"\x89PNG broken").unwrap();
        let (text, data) = reg.verify(&a.id).unwrap();
        assert_eq!(data["verified"], false, "{text}");
        assert_eq!(data["checks"]["sha256"], false);
        assert_eq!(data["checks"]["decode"], false);
        std::fs::remove_file(&png).unwrap();
        assert_eq!(reg.verify(&a.id).unwrap().1["checks"]["exists"], false);
        assert!(reg.verify("art-nope").is_err());
        assert!(
            reg.record("render", png.to_str().unwrap(), None, None, None, None)
                .is_none()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn blend_and_glb_headers_are_checked() {
        let dir =
            std::env::temp_dir().join(format!("bmcp_hdr_{}_{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let blend = dir.join("a.blend");
        std::fs::write(&blend, b"BLENDER-v405RENDH").unwrap();
        assert!(matches!(decode_check(&blend), Some(Ok(_))));
        std::fs::write(&blend, b"garbage").unwrap();
        assert!(matches!(decode_check(&blend), Some(Err(_))));
        let glb = dir.join("a.glb");
        std::fs::write(&glb, b"glTF\x02\0\0\0").unwrap();
        assert!(matches!(decode_check(&glb), Some(Ok(_))));
        assert!(decode_check(&dir.join("a.fbx")).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
