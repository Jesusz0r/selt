//! Transactional, descriptor-bound session retention (`v0.1.80:electron/session-retention/*`).
//!
//! Coordinates cross-process retention locks (`.retention.lock`), a durable usage
//! ledger (`.retention-ledger.json`), active session claim files (`.claims/*.claim`),
//! and fail-closed symlink/inode-verified removal (delegating bound directory removal
//! to `selt-core` when available).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write as _;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::json;

const LOCK_FILE_NAME: &str = ".retention.lock";
const LEDGER_FILE_NAME: &str = ".retention-ledger.json";
const CLAIMS_DIR_NAME: &str = ".claims";
const STALE_LOCK_AGE_MS: u64 = 5 * 60 * 1_000;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerEntry {
    pub session_id: String,
    pub last_used_ms: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RetentionLedger {
    version: u32,
    entries: BTreeMap<String, LedgerEntry>,
}

struct RetentionLockGuard {
    path: PathBuf,
}

impl Drop for RetentionLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

struct SessionEntryMeta {
    id: String,
    path: PathBuf,
    mtime_ms: u64,
    bytes: u64,
    protected: bool,
    #[cfg(unix)]
    dev_ino: Option<(u64, u64)>,
}

/// Transactional owner for bounded session directory retention.
pub struct SessionRetentionOwner {
    sessions_root: PathBuf,
}

impl SessionRetentionOwner {
    pub fn new(sessions_root: impl Into<PathBuf>) -> Self {
        Self {
            sessions_root: sessions_root.into(),
        }
    }

    pub fn sessions_root(&self) -> &Path {
        &self.sessions_root
    }

    /// Record or refresh a session claim file so concurrent retention skips it.
    pub fn acquire_claim(&self, session_id: &str, owner: &str) -> Result<PathBuf, String> {
        let clean = sanitize_session_id(session_id)?;
        let claims_dir = self.sessions_root.join(CLAIMS_DIR_NAME);
        fs::create_dir_all(&claims_dir).map_err(|e| e.to_string())?;
        let path = claims_dir.join(format!("{clean}.claim"));
        let payload = json!({
            "sessionId": clean,
            "owner": owner,
            "pid": std::process::id(),
            "claimedAtMs": now_ms(),
        });
        let bytes = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        durable_atomic_write(&path, &bytes).map_err(|e| e.to_string())?;
        Ok(path)
    }

    /// Release a previously acquired session claim.
    pub fn release_claim(&self, session_id: &str) {
        if let Ok(clean) = sanitize_session_id(session_id) {
            let _ = fs::remove_file(
                self.sessions_root
                    .join(CLAIMS_DIR_NAME)
                    .join(format!("{clean}.claim")),
            );
        }
    }

    /// Update the durable usage ledger for `session_id`.
    pub fn record_usage(
        &self,
        session_id: &str,
        bytes: u64,
        used_at_ms: u64,
    ) -> Result<(), String> {
        let clean = sanitize_session_id(session_id)?;
        let mut ledger = self.load_ledger();
        ledger.entries.insert(
            clean.clone(),
            LedgerEntry {
                session_id: clean,
                last_used_ms: used_at_ms,
                bytes,
            },
        );
        self.save_ledger(&ledger)
    }

    pub fn ledger_entries(&self) -> BTreeMap<String, LedgerEntry> {
        self.load_ledger().entries
    }

    /// Run a fail-closed, lock-guarded retention pass under `sessions_root`.
    pub fn prune(
        &self,
        active_session_ids: &BTreeSet<String>,
        policy: &RetentionPolicy,
        now_ms: u64,
    ) -> RetentionReport {
        let Ok(root_meta) = fs::symlink_metadata(&self.sessions_root) else {
            return RetentionReport::default();
        };
        if !root_meta.file_type().is_dir() || root_meta.file_type().is_symlink() {
            return RetentionReport::default();
        }
        let Some(_lock) = self.acquire_process_lock(now_ms) else {
            return RetentionReport::default();
        };

        let claimed = self.read_claimed_sessions();
        let mut ledger = self.load_ledger();
        let before_entries = ledger.entries.clone();
        let Ok(rd) = fs::read_dir(&self.sessions_root) else {
            return RetentionReport::default();
        };

        let mut entries = Vec::new();
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = ent.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            let id = name.strip_suffix(".jsonl").unwrap_or(&name).to_string();
            let (bytes, disk_mtime, has_lock) = dir_stats(&path);
            let mtime_ms = ledger
                .entries
                .get(&id)
                .map(|e| e.last_used_ms.max(disk_mtime))
                .unwrap_or(disk_mtime);
            let protected = active_session_ids.contains(&id) || claimed.contains(&id) || has_lock;
            entries.push(SessionEntryMeta {
                id,
                path,
                mtime_ms,
                bytes,
                protected,
                #[cfg(unix)]
                dev_ino: Some((meta.dev(), meta.ino())),
            });
        }

        entries.sort_by(|a, b| {
            b.protected
                .cmp(&a.protected)
                .then_with(|| b.mtime_ms.cmp(&a.mtime_ms))
                .then_with(|| a.id.cmp(&b.id))
        });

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

            if !entry.protected
                && (too_old || over_count || over_bytes)
                && remove_session_descriptor_bound(&self.sessions_root, &entry)
            {
                ledger.entries.remove(&entry.id);
                report.pruned += 1;
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.bytes);
                continue;
            }
            ledger.entries.insert(
                entry.id.clone(),
                LedgerEntry {
                    session_id: entry.id,
                    last_used_ms: entry.mtime_ms,
                    bytes: entry.bytes,
                },
            );
            kept_count += 1;
            kept_bytes = kept_bytes.saturating_add(entry.bytes);
        }

        if report.pruned > 0 || ledger.entries != before_entries {
            let _ = self.save_ledger(&ledger);
        }
        report.kept = kept_count;
        report
    }

    fn acquire_process_lock(&self, now_ms: u64) -> Option<RetentionLockGuard> {
        let lock_path = self.sessions_root.join(LOCK_FILE_NAME);
        if let Ok(meta) = fs::symlink_metadata(&lock_path) {
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let dead_owner = fs::read_to_string(&lock_path)
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
                .and_then(|v| v.get("pid").and_then(serde_json::Value::as_u64))
                .and_then(|p| u32::try_from(p).ok())
                .is_some_and(|pid| !is_pid_alive(pid));
            if dead_owner || now_ms.saturating_sub(mtime) > STALE_LOCK_AGE_MS {
                let _ = fs::remove_file(&lock_path);
            }
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&lock_path)
            .ok()?;
        let _ = writeln!(file, "{{\"pid\":{},\"ts\":{now_ms}}}", std::process::id());
        Some(RetentionLockGuard { path: lock_path })
    }

    fn read_claimed_sessions(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let Ok(rd) = fs::read_dir(self.sessions_root.join(CLAIMS_DIR_NAME)) else {
            return out;
        };
        for ent in rd.flatten() {
            let name = ent.file_name().to_string_lossy().to_string();
            let Some(id) = name.strip_suffix(".claim") else {
                continue;
            };
            let claim_path = ent.path();
            if let Ok(raw) = fs::read_to_string(&claim_path)
                && let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw)
                && let Some(pid) = val
                    .get("pid")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|p| u32::try_from(p).ok())
                && !is_pid_alive(pid)
            {
                let _ = fs::remove_file(&claim_path);
                continue;
            }
            out.insert(id.to_string());
        }
        out
    }

    fn load_ledger(&self) -> RetentionLedger {
        let path = self.sessions_root.join(LEDGER_FILE_NAME);
        let Ok(raw) = fs::read(&path) else {
            return RetentionLedger {
                version: 1,
                entries: BTreeMap::new(),
            };
        };
        serde_json::from_slice(&raw).unwrap_or(RetentionLedger {
            version: 1,
            entries: BTreeMap::new(),
        })
    }

    fn save_ledger(&self, ledger: &RetentionLedger) -> Result<(), String> {
        let mut copy = ledger.clone();
        copy.version = 1;
        let bytes = serde_json::to_vec_pretty(&copy).map_err(|e| e.to_string())?;
        durable_atomic_write(&self.sessions_root.join(LEDGER_FILE_NAME), &bytes)
            .map_err(|e| e.to_string())
    }
}

fn remove_session_descriptor_bound(sessions_root: &Path, entry: &SessionEntryMeta) -> bool {
    let Ok(cur_meta) = fs::symlink_metadata(&entry.path) else {
        return false;
    };
    if cur_meta.file_type().is_symlink() {
        return false;
    }
    #[cfg(unix)]
    if let Some((dev, ino)) = entry.dev_ino
        && (cur_meta.dev() != dev || cur_meta.ino() != ino)
    {
        return false;
    }

    if cur_meta.is_dir() {
        #[cfg(unix)]
        {
            let Ok(canonical_root) = fs::canonicalize(sessions_root) else {
                return false;
            };
            let Ok(root_meta) = fs::symlink_metadata(&canonical_root) else {
                return false;
            };
            let Some(leaf) = entry.path.file_name().and_then(|s| s.to_str()) else {
                return false;
            };
            let root_id = json!({
                "dev": root_meta.dev().to_string(),
                "ino": root_meta.ino().to_string(),
            });
            let root_str = canonical_root.to_string_lossy().into_owned();
            let Ok(bound) = selt_core::dispatch(
                "promotion-bound-open-directory",
                &json!({
                    "path": root_str,
                    "expectedIdentity": root_id,
                }),
            ) else {
                return false;
            };
            let Some(cap) = bound.pointer("/result/capability") else {
                return false;
            };
            selt_core::dispatch(
                "promotion-bound-remove-tree",
                &json!({
                    "root": root_str,
                    "rootIdentity": root_id,
                    "rootCapability": cap,
                    "parentIdentity": root_id,
                    "components": [leaf],
                    "expectedIdentity": {
                        "dev": cur_meta.dev().to_string(),
                        "ino": cur_meta.ino().to_string(),
                    },
                }),
            )
            .is_ok()
        }
        #[cfg(not(unix))]
        {
            let _ = sessions_root;
            fs::remove_dir_all(&entry.path).is_ok()
        }
    } else {
        fs::remove_file(&entry.path).is_ok()
    }
}

fn is_pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        let Ok(p) = libc::pid_t::try_from(pid) else {
            return false;
        };
        if p <= 0 {
            return false;
        }
        // SAFETY: `libc::kill(pid, 0)` performs a liveness check without sending a signal.
        let rc = unsafe { libc::kill(p, 0) };
        if rc == 0 {
            return true;
        }
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        true
    }
}

fn sanitize_session_id(raw: &str) -> Result<String, String> {
    let clean = raw.trim();
    if clean.is_empty()
        || clean.len() > 128
        || clean.contains(['/', '\\', '\0'])
        || clean == "."
        || clean == ".."
    {
        return Err("invalid session id".to_string());
    }
    Ok(clean.to_string())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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

/// Prune old inactive session bundles under `sessions_root` via `SessionRetentionOwner`.
pub fn prune_old_sessions(
    sessions_root: &Path,
    active_session_ids: &BTreeSet<String>,
    policy: &RetentionPolicy,
    now_ms: u64,
) -> RetentionReport {
    SessionRetentionOwner::new(sessions_root).prune(active_session_ids, policy, now_ms)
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
    fn prunes_excess_sessions_while_protecting_active_claimed_and_locked() {
        let root = temp_root("prune");
        for (id, pad) in [
            ("sess-active", 512),
            ("sess-claimed", 512),
            ("sess-locked", 512),
            ("sess-old-1", 1024),
            ("sess-old-2", 1024),
        ] {
            let dir = root.join(id).join("current");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("session.jsonl"), "x".repeat(pad)).unwrap();
        }
        fs::write(root.join("sess-locked").join("active.lock"), "1").unwrap();

        let owner = SessionRetentionOwner::new(&root);
        owner.acquire_claim("sess-claimed", "worldline-a").unwrap();
        owner.record_usage("sess-active", 512, 9_000).unwrap();

        let active = BTreeSet::from(["sess-active".to_string()]);
        let policy = RetentionPolicy {
            max_sessions: 3,
            max_age_ms: 0,
            max_total_bytes: 1024 * 1024,
        };
        let report = owner.prune(&active, &policy, 10_000);
        assert_eq!(report.scanned, 5);
        assert!(root.join("sess-active").is_dir());
        assert!(root.join("sess-claimed").is_dir());
        assert!(root.join("sess-locked").is_dir());
        assert!(report.pruned >= 1);
        assert!(report.reclaimed_bytes >= 1024);
        assert!(root.join(LEDGER_FILE_NAME).is_file());
        assert!(!root.join(LOCK_FILE_NAME).exists());

        owner.release_claim("sess-claimed");
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn prunes_session_and_reaps_stale_claim_owned_by_dead_pid() {
        let root = temp_root("stale-claim");
        for id in ["sess-live", "sess-stale"] {
            let dir = root.join(id).join("current");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("session.jsonl"), "x".repeat(512)).unwrap();
        }
        // Obtain a guaranteed-dead PID by spawning and reaping a trivial child.
        let mut child = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        assert!(!is_pid_alive(dead_pid));

        let claims_dir = root.join(CLAIMS_DIR_NAME);
        fs::create_dir_all(&claims_dir).unwrap();
        let stale_claim = claims_dir.join("sess-stale.claim");
        fs::write(
            &stale_claim,
            format!(
                r#"{{"sessionId":"sess-stale","owner":"dead","pid":{dead_pid},"claimedAtMs":1}}"#
            ),
        )
        .unwrap();

        let owner = SessionRetentionOwner::new(&root);
        let active = BTreeSet::from(["sess-live".to_string()]);
        let policy = RetentionPolicy {
            max_sessions: 1,
            max_age_ms: 0,
            max_total_bytes: 1024 * 1024,
        };
        let report = owner.prune(&active, &policy, 10_000);
        assert_eq!(report.pruned, 1);
        assert!(!stale_claim.exists(), "stale .claim must be reaped");
        assert!(!root.join("sess-stale").exists());
        assert!(root.join("sess-live").is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prune_rejects_symlinked_root_and_skips_unchanged_ledger_write() {
        let base = std::env::temp_dir().join(format!(
            "selt-ret-guard-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let real_root = base.join("real");
        fs::create_dir_all(real_root.join("sess-1/current")).unwrap();
        fs::write(real_root.join("sess-1/current/session.jsonl"), "ok").unwrap();

        #[cfg(unix)]
        {
            let link_root = base.join("link");
            std::os::unix::fs::symlink(&real_root, &link_root).unwrap();
            let policy = RetentionPolicy {
                max_sessions: 0,
                max_age_ms: 0,
                max_total_bytes: 0,
            };
            let rep = SessionRetentionOwner::new(&link_root).prune(&BTreeSet::new(), &policy, 999);
            assert_eq!(rep.pruned, 0);
            assert!(real_root.join("sess-1").is_dir());
        }

        let owner = SessionRetentionOwner::new(&real_root);
        let policy = RetentionPolicy {
            max_sessions: 10,
            max_age_ms: 0,
            max_total_bytes: 1024 * 1024,
        };
        let rep1 = owner.prune(&BTreeSet::new(), &policy, 10_000);
        assert_eq!(rep1.kept, 1);
        let ledger_path = real_root.join(LEDGER_FILE_NAME);
        let mtime1 = fs::metadata(&ledger_path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let rep2 = owner.prune(&BTreeSet::new(), &policy, 20_000);
        assert_eq!(rep2.pruned, 0);
        assert_eq!(rep2.kept, 1);
        let mtime2 = fs::metadata(&ledger_path).unwrap().modified().unwrap();
        assert_eq!(mtime1, mtime2, "unchanged prune must not rewrite ledger");

        let _ = fs::remove_dir_all(&base);
    }
}
