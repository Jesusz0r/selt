//! Per-project storage key registry for terminal rosters, core session
//! directories, Session Search, and mine marks. One owner.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::durable_write::durable_atomic_write;

/// Canonical storage key for the standalone "General" (no-folder) workspace.
pub const GENERAL_WORKSPACE_KEY: &str = "__general__";

/// Cap on remembered project claims (oldest evicted first).
pub const MAX_PROJECT_KEY_CLAIMS: usize = 1024;

/// Sessions directory name for a project path. One sanitizer for picker and install.
///
/// Folds `/a/my-app` and `/a/my/app` into `--a-my-app--`.
pub fn sanitize_session_dir(abs_path: &str) -> String {
    let trimmed = abs_path
        .trim_start_matches(['/', '\\'])
        .trim_end_matches(['/', '\\']);
    let sanitized: String = trimmed
        .chars()
        .map(|ch| match ch {
            '/' | '\\' | ':' => '-',
            other => other,
        })
        .collect();
    format!("--{sanitized}--")
}

#[derive(Debug, Serialize, Deserialize)]
struct ClaimsFile {
    claims: BTreeMap<String, String>,
}

enum RegistryState {
    Unloaded,
    Corrupt,
    /// Insertion-ordered `(key, canonical_root)` pairs.
    Loaded(Vec<(String, String)>),
}

/// Thread-safe, crash-durable registry mapping colliding sanitized directory
/// names to distinct `<base>`, `<base>2`, `<base>3`, ... keys.
pub struct ProjectKeyRegistry {
    file: PathBuf,
    state: Mutex<RegistryState>,
}

impl ProjectKeyRegistry {
    pub fn new(file: PathBuf) -> Self {
        Self {
            file,
            state: Mutex::new(RegistryState::Unloaded),
        }
    }

    /// Returns the durable storage key for `canonical_root`, claiming one if absent.
    pub fn key_for(&self, canonical_root: &str) -> Result<String, io::Error> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("project key registry mutex poisoned"))?;

        if matches!(*guard, RegistryState::Unloaded) {
            *guard = self.load_from_disk();
        }

        let base = sanitize_session_dir(canonical_root);
        let claims = match &mut *guard {
            RegistryState::Unloaded => unreachable!(),
            RegistryState::Corrupt => return Ok(base),
            RegistryState::Loaded(entries) => entries,
        };

        if let Some((existing_key, _)) = claims.iter().find(|(_, owner)| owner == canonical_root) {
            return Ok(existing_key.clone());
        }

        let mut candidate = base.clone();
        let mut n = 2usize;
        while claims.iter().any(|(k, _)| k == &candidate) {
            candidate = format!("{base}{n}");
            n += 1;
        }

        let mut next = claims.clone();
        next.push((candidate.clone(), canonical_root.to_string()));
        while next.len() > MAX_PROJECT_KEY_CLAIMS {
            next.remove(0);
        }

        let serialized_map: BTreeMap<String, String> = next.iter().cloned().collect();
        let payload = serde_json::to_string(&ClaimsFile {
            claims: serialized_map,
        })
        .map_err(io::Error::other)?;
        if let Some(parent) = self.file.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        durable_atomic_write(&self.file, format!("{payload}\n").as_bytes())
            .map_err(|e| e.source)?;

        *claims = next;
        Ok(candidate)
    }

    fn load_from_disk(&self) -> RegistryState {
        let raw = match fs::read_to_string(&self.file) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return RegistryState::Loaded(Vec::new());
            }
            Err(_) => return RegistryState::Corrupt,
        };

        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw) else {
            return RegistryState::Corrupt;
        };

        let mut entries = Vec::new();
        if let Some(claims_obj) = parsed.get("claims").and_then(|v| v.as_object()) {
            for (key, val) in claims_obj {
                if let Some(root) = val.as_str()
                    && key.starts_with(&sanitize_session_dir(root))
                {
                    entries.push((key.clone(), root.to_string()));
                }
            }
        }
        RegistryState::Loaded(entries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn sanitize_session_dir_matches_selt_format() {
        assert_eq!(sanitize_session_dir("/Users/dev/app/"), "--Users-dev-app--");
        assert_eq!(sanitize_session_dir(r"C:\repo\x"), "--C--repo-x--");
    }

    #[test]
    fn registry_disambiguates_colliding_roots_and_persists() {
        let dir = std::env::temp_dir().join(format!("selt-pkeys-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project-keys.json");

        let reg = ProjectKeyRegistry::new(file.clone());
        let k1 = reg.key_for("/a/my-app").unwrap();
        let k2 = reg.key_for("/a/my/app").unwrap();
        assert_eq!(k1, "--a-my-app--");
        assert_eq!(k2, "--a-my-app--2");

        // Reloading from disk returns the exact same keys.
        let reg2 = ProjectKeyRegistry::new(file);
        assert_eq!(reg2.key_for("/a/my/app").unwrap(), "--a-my-app--2");
        assert_eq!(reg2.key_for("/a/my-app").unwrap(), "--a-my-app--");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_does_not_overwrite_corrupt_file() {
        let dir = std::env::temp_dir().join(format!("selt-pkeys-bad-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project-keys.json");
        fs::write(&file, "{corrupt json").unwrap();

        let reg = ProjectKeyRegistry::new(file.clone());
        assert_eq!(reg.key_for("/a/b").unwrap(), "--a-b--");
        assert_eq!(fs::read_to_string(&file).unwrap(), "{corrupt json");

        let _ = fs::remove_dir_all(&dir);
    }
}
