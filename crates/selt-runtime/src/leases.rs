//! Canonical single-writer tree lease manager.
//!
//! Ensures at most one writer holds an active lease on any canonical project root.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WriteLeaseId(String);

impl WriteLeaseId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeaseError {
    Conflict {
        root: PathBuf,
        current_owner: String,
    },
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Conflict {
                root,
                current_owner,
            } => write!(
                f,
                "write lease already held on {} by {}",
                root.display(),
                current_owner
            ),
        }
    }
}

impl std::error::Error for LeaseError {}

#[derive(Debug, Clone)]
struct ActiveLease {
    id: WriteLeaseId,
    owner: String,
}

#[derive(Debug, Default)]
pub struct LeaseManager {
    by_root: HashMap<PathBuf, ActiveLease>,
    by_id: HashMap<WriteLeaseId, PathBuf>,
}

impl LeaseManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Acquires a write lease on `project_root` for `owner`.
    /// Re-acquiring by the same `owner` returns the existing lease id.
    pub fn acquire(
        &mut self,
        project_root: &Path,
        owner: &str,
    ) -> Result<WriteLeaseId, LeaseError> {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        if let Some(existing) = self.by_root.get(&canonical) {
            if existing.owner == owner {
                return Ok(existing.id.clone());
            }
            return Err(LeaseError::Conflict {
                root: canonical,
                current_owner: existing.owner.clone(),
            });
        }
        let id = WriteLeaseId(Uuid::new_v4().to_string());
        self.by_root.insert(
            canonical.clone(),
            ActiveLease {
                id: id.clone(),
                owner: owner.to_string(),
            },
        );
        self.by_id.insert(id.clone(), canonical);
        Ok(id)
    }

    pub fn release(&mut self, lease_id: &WriteLeaseId) -> bool {
        let Some(root) = self.by_id.remove(lease_id) else {
            return false;
        };
        self.by_root.remove(&root);
        true
    }

    pub fn active_owner(&self, project_root: &Path) -> Option<&str> {
        let canonical =
            std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
        self.by_root.get(&canonical).map(|l| l.owner.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn acquire_conflict_release_and_reacquire() {
        let mut mgr = LeaseManager::new();
        let root = std::env::temp_dir();

        let lease1 = mgr.acquire(&root, "editor").unwrap();
        assert_eq!(mgr.active_owner(&root), Some("editor"));
        assert_eq!(mgr.acquire(&root, "editor").unwrap(), lease1);

        let err = mgr.acquire(&root, "agent-term-1").unwrap_err();
        assert!(matches!(err, LeaseError::Conflict { .. }));

        assert!(mgr.release(&lease1));
        assert!(!mgr.release(&lease1));
        assert_eq!(mgr.active_owner(&root), None);

        let lease2 = mgr.acquire(&root, "agent-term-1").unwrap();
        assert_ne!(lease1, lease2);
        assert_eq!(mgr.active_owner(&root), Some("agent-term-1"));
    }
}
