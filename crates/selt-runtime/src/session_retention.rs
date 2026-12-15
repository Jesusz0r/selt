//! Automatic session retention and bounded cleanup (`v0.1.80:electron/session-retention/*`).
//!
//! Enforces per-project session count, age, and total byte caps while never
//! removing active sessions or locked directories.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_sessions: usize,
    pub max_age_ms: u64,
    pub max_total_bytes: u64,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_sessions: 50,
            max_age_ms: 30 * 24 * 60 * 60 * 1_000, // 30 days
            max_total_bytes: 256 * 1024 * 1024,    // 256 MiB
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RetentionReport {
    pub scanned: usize,
    pub kept: usize,
    pub pruned: usize,
    pub reclaimed_bytes: u64,
}

struct SessionEntryMeta {
    id: String,
    path: PathBuf,
    mtime_ms: u64,
    bytes: u64,
    protected: bool,
}

fn dir_stats(path: &Path) -> (u64, u64, bool) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return (0, 0, false);
    };
    let mut newest = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if meta.is_file() {
        return (meta.len(), newest, false);
    }
    if !meta.is_dir() {
        return (0, newest, false);
    }
    let mut total_bytes = 0u64;
    let mut locked = false;
    if let Ok(rd) = fs::read_dir(path) {
        for ent in rd.flatten() {
            let name = ent.file_name();
            if name.to_string_lossy().ends_with(".lock") {
                locked = true;
            }
            let (b, m, sub_lock) = dir_stats(&ent.path());
            total_bytes = total_bytes.saturating_add(b);
            newest = newest.max(m);
            locked |= sub_lock;
        }
    }
    (total_bytes, newest, locked)
}

/// Prune old inactive session bundles under `sessions_root` according to `policy`.
pub fn prune_old_sessions(
    sessions_root: &Path,
    active_session_ids: &BTreeSet<String>,
    policy: &RetentionPolicy,
    now_ms: u64,
) -> RetentionReport {
    let Ok(rd) = fs::read_dir(sessions_root) else {
        return RetentionReport::default();
    };
    let mut entries = Vec::new();
    for ent in rd.flatten() {
        let path = ent.path();
        let name = ent.file_name().to_string_lossy().to_string();
        let id = name.strip_suffix(".jsonl").unwrap_or(&name).to_string();
        let (bytes, mtime_ms, has_lock) = dir_stats(&path);
        let protected = active_session_ids.contains(&id) || has_lock;
        entries.push(SessionEntryMeta {
            id,
            path,
            mtime_ms,
            bytes,
            protected,
        });
    }

    // Newest first so oldest unprotected sessions are pruned first.
    entries.sort_by(|a, b| b.mtime_ms.cmp(&a.mtime_ms).then_with(|| a.id.cmp(&b.id)));

    let mut report = RetentionReport {
        scanned: entries.len(),
        ..RetentionReport::default()
    };
    let mut kept_count = 0usize;
    let mut kept_bytes = 0u64;

    for entry in entries {
        let too_old =
            policy.max_age_ms > 0 && now_ms.saturating_sub(entry.mtime_ms) > policy.max_age_ms;
        let over_count = kept_count >= policy.max_sessions;
        let over_bytes =
            kept_bytes.saturating_add(entry.bytes) > policy.max_total_bytes && kept_count > 0;

        if !entry.protected && (too_old || over_count || over_bytes) {
            let removed = if entry.path.is_dir() {
                fs::remove_dir_all(&entry.path).is_ok()
            } else {
                fs::remove_file(&entry.path).is_ok()
            };
            if removed {
                report.pruned += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.bytes);
                continue;
            }
        }
        kept_count += 1;
        kept_bytes = kept_bytes.saturating_add(entry.bytes);
    }

    report.kept = kept_count;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-retention-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn prunes_excess_sessions_while_protecting_active_and_locked() {
        let root = temp_root("prune");
        for (id, pad) in [
            ("sess-active", 512),
            ("sess-locked", 512),
            ("sess-old-1", 1024),
            ("sess-old-2", 1024),
        ] {
            let dir = root.join(id).join("current");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("session.jsonl"), "x".repeat(pad)).unwrap();
        }
        fs::write(root.join("sess-locked").join("active.lock"), "1").unwrap();

        let active = BTreeSet::from(["sess-active".to_string()]);
        let policy = RetentionPolicy {
            max_sessions: 2,
            max_age_ms: 0,
            max_total_bytes: 1024 * 1024,
        };
        let report = prune_old_sessions(&root, &active, &policy, u64::MAX);
        assert_eq!(report.scanned, 4);
        assert!(root.join("sess-active").is_dir());
        assert!(root.join("sess-locked").is_dir());
        assert!(report.pruned >= 1);
        assert!(report.reclaimed_bytes >= 1024);

        let _ = fs::remove_dir_all(&root);
    }
}
