//! Best-effort atomic (no-`fsync`) per-project unsaved editor drafts.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;

use selt_shared::durable_write::atomic_write_no_sync;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DraftRecord {
    rel_path: String,
    content: String,
}

#[derive(Debug, Clone)]
pub struct DraftStore {
    base_dir: PathBuf,
}

impl DraftStore {
    pub fn new(base_dir: PathBuf) -> Self {
        Self { base_dir }
    }

    fn project_dir(&self, storage_key: &str) -> PathBuf {
        self.base_dir.join("drafts").join(storage_key)
    }

    fn draft_file_name(rel_path: &str) -> String {
        let digest = Sha256::digest(rel_path.as_bytes());
        let mut out = String::with_capacity(69);
        for b in digest {
            use std::fmt::Write;
            let _ = write!(&mut out, "{b:02x}");
        }
        out.push_str(".json");
        out
    }

    pub fn save_draft(&self, storage_key: &str, rel_path: &str, content: &str) -> io::Result<()> {
        let dir = self.project_dir(storage_key);
        fs::create_dir_all(&dir)?;
        let file = dir.join(Self::draft_file_name(rel_path));
        let payload = serde_json::to_string(&DraftRecord {
            rel_path: rel_path.to_string(),
            content: content.to_string(),
        })
        .map_err(io::Error::other)?;
        atomic_write_no_sync(&file, payload.as_bytes()).map_err(|e| e.source)
    }

    pub fn load_drafts(&self, storage_key: &str) -> BTreeMap<String, String> {
        let dir = self.project_dir(storage_key);
        let Ok(entries) = fs::read_dir(&dir) else {
            return BTreeMap::new();
        };
        let mut out = BTreeMap::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            if let Ok(record) = serde_json::from_str::<DraftRecord>(&raw) {
                out.insert(record.rel_path, record.content);
            }
        }
        out
    }

    pub fn clear_draft(&self, storage_key: &str, rel_path: &str) -> io::Result<()> {
        let file = self
            .project_dir(storage_key)
            .join(Self::draft_file_name(rel_path));
        match fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn draft_store_saves_reloads_and_clears() {
        let base = std::env::temp_dir().join(format!("selt-drafts-{}", Uuid::new_v4()));
        let store = DraftStore::new(base.clone());

        store
            .save_draft("--proj--", "src/main.rs", "fn main() {}\n")
            .unwrap();
        store.save_draft("--proj--", "README.md", "# Hi\n").unwrap();
        let deep_path = format!("{}/file.rs", "very_long_segment_".repeat(12));
        assert!(deep_path.len() > 200);
        store
            .save_draft("--proj--", &deep_path, "pub fn deep() {}\n")
            .unwrap();

        let loaded = DraftStore::new(base.clone()).load_drafts("--proj--");
        assert_eq!(
            loaded.get("src/main.rs").map(String::as_str),
            Some("fn main() {}\n")
        );
        assert_eq!(loaded.get("README.md").map(String::as_str), Some("# Hi\n"));
        assert_eq!(
            loaded.get(&deep_path).map(String::as_str),
            Some("pub fn deep() {}\n")
        );

        store.clear_draft("--proj--", "src/main.rs").unwrap();
        store.clear_draft("--proj--", &deep_path).unwrap();
        let after = store.load_drafts("--proj--");
        assert!(!after.contains_key("src/main.rs"));
        assert!(!after.contains_key(&deep_path));
        assert!(after.contains_key("README.md"));

        let _ = fs::remove_dir_all(&base);
    }
}
