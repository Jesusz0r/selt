//! Per-project storage key registry for terminal rosters, core session
//! directories, Session Search, and mine marks. One owner.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::durable_write::{durable_atomic_write, reap_write_temps};

/// Canonical storage key for the standalone "General" (no-folder) workspace.
pub const GENERAL_WORKSPACE_KEY: &str = "__general__";

/// Normalizes empty or legacy workspace key aliases (`""`, `"general"`,
/// `"__default__"`, `"__general__"`) to [`GENERAL_WORKSPACE_KEY`].
pub fn canonicalize_project_key(raw: &str) -> String {
    if raw.is_empty() || raw == "general" || raw == "__default__" || raw == GENERAL_WORKSPACE_KEY {
        GENERAL_WORKSPACE_KEY.to_string()
    } else {
        raw.to_string()
    }
}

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

/// Insertion-ordered `(key, canonical_root)` list serialized as a JSON object
/// so existing `{"claims": {...}}` files remain 100% compatible while preserving
/// exact insertion order for oldest-first eviction.
#[derive(Debug, Default)]
struct OrderedClaims(Vec<(String, String)>);

impl Serialize for OrderedClaims {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (key, root) in &self.0 {
            map.serialize_entry(key, root)?;
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OrderedClaims {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ClaimsVisitor;

        impl<'de> serde::de::Visitor<'de> for ClaimsVisitor {
            type Value = OrderedClaims;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map of project keys to canonical root paths")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                let mut entries: Vec<(String, String)> = Vec::new();
                while let Some((key, value)) = map.next_entry::<String, serde_json::Value>()? {
                    if let Some(root) = value.as_str()
                        && key.starts_with(&sanitize_session_dir(root))
                    {
                        if let Some(existing) = entries.iter_mut().find(|(k, _)| k == &key) {
                            existing.1 = root.to_string();
                        } else {
                            entries.push((key, root.to_string()));
                        }
                    }
                }
                Ok(OrderedClaims(entries))
            }
        }

        deserializer.deserialize_map(ClaimsVisitor)
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ClaimsFile {
    #[serde(default)]
    claims: OrderedClaims,
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

#[cfg(unix)]
pub(crate) struct FileLockGuard {
    file: fs::File,
}

#[cfg(unix)]
impl FileLockGuard {
    pub(crate) fn acquire(lock_path: &Path) -> io::Result<Self> {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(lock_path)?;
        let fd = file.as_raw_fd();
        loop {
            // SAFETY: `fd` is an open file descriptor owned by `file`.
            let rc = unsafe { libc::flock(fd, libc::LOCK_EX) };
            if rc == 0 {
                return Ok(Self { file });
            }
            let err = io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return Err(err);
        }
    }
}

#[cfg(unix)]
impl Drop for FileLockGuard {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd as _;
        // SAFETY: `self.file` is still open until after `Drop::drop` finishes.
        unsafe {
            let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
pub(crate) struct FileLockGuard;

#[cfg(not(unix))]
impl FileLockGuard {
    pub(crate) fn acquire(_lock_path: &Path) -> io::Result<Self> {
        Ok(Self)
    }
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

    /// Read-only lookup returning an already-claimed storage key for `canonical_root`
    /// without creating or modifying `project-keys.json`.
    pub fn lookup_key(&self, canonical_root: &str) -> Option<String> {
        let raw = fs::read_to_string(&self.file).ok()?;
        let parsed: ClaimsFile = serde_json::from_str(&raw).ok()?;
        parsed
            .claims
            .0
            .into_iter()
            .find(|(_, owner)| owner == canonical_root)
            .map(|(key, _)| key)
    }

    /// Returns the durable storage key for `canonical_root`, claiming one if absent.
    pub fn key_for(&self, canonical_root: &str) -> Result<String, io::Error> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| io::Error::other("project key registry mutex poisoned"))?;

        let base = sanitize_session_dir(canonical_root);

        match &*guard {
            RegistryState::Corrupt => return Ok(base),
            RegistryState::Loaded(entries) => {
                if let Some((existing_key, _)) =
                    entries.iter().find(|(_, owner)| owner == canonical_root)
                {
                    return Ok(existing_key.clone());
                }
            }
            RegistryState::Unloaded => {}
        }

        if let Some(parent) = self.file.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let _flock = FileLockGuard::acquire(&lock_path_for(&self.file))?;
        *guard = self.load_from_disk()?;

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

        let payload = serde_json::to_string(&ClaimsFile {
            claims: OrderedClaims(next.clone()),
        })
        .map_err(io::Error::other)?;
        reap_write_temps(&self.file);
        durable_atomic_write(&self.file, format!("{payload}\n").as_bytes())
            .map_err(|e| e.source)?;

        *claims = next;
        Ok(candidate)
    }

    fn load_from_disk(&self) -> io::Result<RegistryState> {
        reap_write_temps(&self.file);
        let raw = match fs::read_to_string(&self.file) {
            Ok(s) => s,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                return Ok(RegistryState::Loaded(Vec::new()));
            }
            Err(err) if err.kind() == io::ErrorKind::InvalidData => {
                return Ok(RegistryState::Corrupt);
            }
            Err(err) => return Err(err),
        };

        let Ok(parsed) = serde_json::from_str::<ClaimsFile>(&raw) else {
            return Ok(RegistryState::Corrupt);
        };
        Ok(RegistryState::Loaded(parsed.claims.0))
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

    #[test]
    fn registry_preserves_insertion_order_and_evicts_oldest() {
        let dir = std::env::temp_dir().join(format!("selt-pkeys-order-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project-keys.json");

        let reg = ProjectKeyRegistry::new(file.clone());
        assert_eq!(reg.key_for("/z-first").unwrap(), "--z-first--");
        assert_eq!(reg.key_for("/a-second").unwrap(), "--a-second--");

        // Verify disk JSON keeps insertion order (`--z-first--` before `--a-second--`).
        let raw = fs::read_to_string(&file).unwrap();
        let z_pos = raw.find("--z-first--").unwrap();
        let a_pos = raw.find("--a-second--").unwrap();
        assert!(z_pos < a_pos, "expected insertion order on disk: {raw}");

        // Reload in a fresh registry and push past MAX_PROJECT_KEY_CLAIMS to trigger eviction.
        let mut seed_entries = Vec::with_capacity(MAX_PROJECT_KEY_CLAIMS);
        seed_entries.push(("--z-first--".to_string(), "/z-first".to_string()));
        seed_entries.push(("--a-second--".to_string(), "/a-second".to_string()));
        for i in 2..MAX_PROJECT_KEY_CLAIMS {
            let root = format!("/m-{i:04}");
            seed_entries.push((sanitize_session_dir(&root), root));
        }
        let seeded = serde_json::to_string(&ClaimsFile {
            claims: OrderedClaims(seed_entries),
        })
        .unwrap();
        fs::write(&file, seeded).unwrap();

        let reg2 = ProjectKeyRegistry::new(file.clone());
        let _ = reg2.key_for("/newest").unwrap();
        let after = fs::read_to_string(&file).unwrap();
        assert!(
            !after.contains("\"--z-first--\""),
            "oldest entry must be evicted first"
        );
        assert!(
            after.contains("\"--a-second--\""),
            "lexicographically smaller newer entry must survive"
        );
        assert!(after.contains("\"--newest--\""));

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn transient_io_error_does_not_permanently_mark_corrupt() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!("selt-pkeys-io-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project-keys.json");

        let seed = ProjectKeyRegistry::new(file.clone());
        assert_eq!(seed.key_for("/a/my-app").unwrap(), "--a-my-app--");
        assert_eq!(seed.key_for("/a/my/app").unwrap(), "--a-my-app--2");

        // Trigger EACCES on first load.
        fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
        let reg = ProjectKeyRegistry::new(file.clone());
        let first_attempt = reg.key_for("/a/my/app");
        // Restore permissions before asserting so cleanup always works (and note root ignores 0o000).
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        if let Err(err) = first_attempt {
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
        // Subsequent call must recover and return the persisted disambiguated key.
        assert_eq!(reg.key_for("/a/my/app").unwrap(), "--a-my-app--2");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn registry_reaps_dead_temps_and_syncs_across_instances() {
        let dir = std::env::temp_dir().join(format!("selt-pkeys-sync-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("project-keys.json");
        let dead_tmp = dir.join(format!("project-keys.json.9999999.{}.tmp", Uuid::new_v4()));
        fs::write(&dead_tmp, b"stale").unwrap();

        let reg_a = ProjectKeyRegistry::new(file.clone());
        let reg_b = ProjectKeyRegistry::new(file.clone());
        assert_eq!(reg_a.key_for("/x/my-app").unwrap(), "--x-my-app--");
        assert_eq!(reg_b.key_for("/x/my/app").unwrap(), "--x-my-app--2");
        assert_eq!(reg_a.key_for("/x/my/app").unwrap(), "--x-my-app--2");
        assert!(!dead_tmp.exists(), "dead temp must be reaped");

        let _ = fs::remove_dir_all(&dir);
    }
}
