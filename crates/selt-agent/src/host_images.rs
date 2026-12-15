//! Staged pending-image reader for `selt-agent` (`v0.1.80:agent-core/host/image-*.ts`).
//!
//! Safely reads images written by the Selt desktop host under
//! `<events_dir>/pending-images-<terminal_id>/`, rejects symlinks/oversized files,
//! validates PNG/JPEG/GIF/WebP magic bytes, and converts them to canonical
//! multimodal content blocks (`{ "type": "image", "source": { "type": "base64", ... } }`).

use std::fs::{self, File};
use std::io::Read as _;
use std::path::Path;

use base64::Engine as _;
use serde_json::{Value, json};

pub const MAX_PENDING_IMAGE_BYTES: usize = 10 * 1024 * 1024;
pub const MAX_ATTACHED_IMAGES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedImage {
    pub id: String,
    pub label: String,
    pub mime_type: String,
    pub bytes_len: usize,
    pub data_b64: String,
}

impl AttachedImage {
    pub fn to_wire_block(&self) -> Value {
        json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": self.mime_type,
                "data": self.data_b64,
            }
        })
    }

    pub fn chip_label(&self) -> String {
        let kb = (self.bytes_len / 1024).max(1);
        format!("[img: {} ({kb} KB)]", self.label)
    }
}

pub fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if bytes.len() >= 3 && &bytes[..3] == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if bytes.len() >= 6 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn read_regular_no_symlink(path: &Path, max_bytes: usize) -> Option<Vec<u8>> {
    let lmeta = fs::symlink_metadata(path).ok()?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return None;
    }
    if lmeta.len() == 0 || lmeta.len() as usize > max_bytes {
        return None;
    }
    let file = File::open(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        let fmeta = file.metadata().ok()?;
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() {
            return None;
        }
    }
    let mut buf = Vec::with_capacity(lmeta.len() as usize);
    file.take((max_bytes + 1) as u64)
        .read_to_end(&mut buf)
        .ok()?;
    if buf.is_empty() || buf.len() > max_bytes {
        return None;
    }
    Some(buf)
}

/// Consume staged images from `<events_dir>/pending-images-<terminal_id>/` up to `remaining_slots`.
pub fn consume_pending_images(
    events_dir: &Path,
    terminal_id: &str,
    remaining_slots: usize,
) -> Vec<AttachedImage> {
    if terminal_id.trim().is_empty() || remaining_slots == 0 {
        return Vec::new();
    }
    let dir = events_dir.join(format!("pending-images-{terminal_id}"));
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut paths: Vec<_> = rd.flatten().map(|e| e.path()).collect();
    paths.sort();

    let mut out = Vec::new();
    for path in paths {
        if out.len() >= remaining_slots {
            break;
        }
        let filename = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_string();
        let bytes = read_regular_no_symlink(&path, MAX_PENDING_IMAGE_BYTES);
        let _ = fs::remove_file(&path);
        let Some(raw) = bytes else {
            continue;
        };
        let Some(mime) = detect_image_mime(&raw) else {
            continue;
        };
        let b64 = base64::engine::general_purpose::STANDARD.encode(&raw);
        out.push(AttachedImage {
            id: filename.clone(),
            label: filename,
            mime_type: mime.to_string(),
            bytes_len: raw.len(),
            data_b64: b64,
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn consumes_valid_png_rejects_bad_magic_and_cleans_staging() {
        let dir = std::env::temp_dir().join(format!("selt-host-img-{}", Uuid::new_v4()));
        let pending = dir.join("pending-images-term-1");
        fs::create_dir_all(&pending).unwrap();

        let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR";
        fs::write(pending.join("001-shot.png"), png).unwrap();
        fs::write(pending.join("002-fake.png"), b"not-an-image").unwrap();

        let images = consume_pending_images(&dir, "term-1", MAX_ATTACHED_IMAGES);
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].mime_type, "image/png");
        assert_eq!(images[0].bytes_len, png.len());
        let wire = images[0].to_wire_block();
        assert_eq!(wire["type"], "image");
        assert_eq!(wire["source"]["media_type"], "image/png");
        assert!(!pending.join("001-shot.png").exists());
        assert!(!pending.join("002-fake.png").exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
