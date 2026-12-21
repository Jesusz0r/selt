//! Crash-safe Worldlines Promotion Journal, startup recovery, persistent
//! `manifest.json` serialization, `RunRegistry`, and disk bundle export
//! (`v0.1.80:electron/worldlines/{promotion-journal,promotion-recovery,comparison-manifest,run-registry}.ts`).

use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::workspace::validate_rel_path;
use crate::worldlines::{
    CandidateInfo, WorldlineChangedFile, WorldlineComparison, WorldlineFileStatus, WorldlineLabel,
};

pub const MANIFEST_FILE_NAME: &str = "manifest.json";
pub const PROMOTION_JOURNAL_FILE_NAME: &str = "promotion-journal.json";
pub const RUN_REGISTRY_FILE_NAME: &str = "run-registry.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromotionPhase {
    Staged,
    Applying,
    Committed,
    RolledBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromotionJournalEntry {
    pub rel_path: String,
    pub status: WorldlineFileStatus,
    pub existed_before: bool,
    pub backup_path: Option<PathBuf>,
    pub applied: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromotionJournal {
    pub version: u32,
    pub comparison_id: String,
    pub label: WorldlineLabel,
    pub primary_root: PathBuf,
    pub merged_tree: String,
    pub phase: PromotionPhase,
    pub created_at_ms: u64,
    #[serde(default)]
    pub owner_pid: Option<u32>,
    pub entries: Vec<PromotionJournalEntry>,
}

/// Exclusive advisory lock guarding Worldline promotions and startup recovery for one `worlds_root`.
pub struct PromotionLockGuard {
    _file: fs::File,
}

/// Attempt to acquire an exclusive non-blocking lock on `<worlds_root>/.promotion.lock`.
/// Returns `Ok(None)` when another promotion or recovery already holds the lock.
pub fn try_lock_promotions(worlds_root: &Path) -> Result<Option<PromotionLockGuard>, String> {
    fs::create_dir_all(worlds_root).map_err(|e| e.to_string())?;
    let lock_path = worlds_root.join(".promotion.lock");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd as _;
        // SAFETY: `file` is an open file descriptor owned by this scope; `flock` only locks the fd.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::WouldBlock
                || err.raw_os_error() == Some(libc::EWOULDBLOCK)
                || err.raw_os_error() == Some(libc::EAGAIN)
            {
                return Ok(None);
            }
            return Err(format!("failed to lock promotions: {err}"));
        }
    }
    Ok(Some(PromotionLockGuard { _file: file }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionRecoveryReport {
    pub comparison_id: String,
    pub action: String,
    pub restored_files: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CandidateManifest {
    label: WorldlineLabel,
    root: PathBuf,
    session_dir: Option<PathBuf>,
    head_state_id: String,
    terminal_id: Option<String>,
    changed_files: Vec<WorldlineChangedFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ComparisonManifest {
    version: u32,
    id: String,
    primary_root: PathBuf,
    source_git_dir: PathBuf,
    object_format: String,
    store_dir: PathBuf,
    store_lifecycle: Map<String, Value>,
    base_state_id: String,
    candidate_a: CandidateManifest,
    candidate_b: CandidateManifest,
    created_at_ms: u64,
    promoted: Option<WorldlineLabel>,
    #[serde(default)]
    challenge_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldlineRunRecord {
    pub run_id: String,
    pub comparison_id: String,
    pub label: WorldlineLabel,
    pub prompt: Option<String>,
    pub session_dir: Option<PathBuf>,
    pub created_at_ms: u64,
    pub status: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRegistry {
    pub version: u32,
    pub runs: Vec<WorldlineRunRecord>,
}

impl RunRegistry {
    pub fn load(worlds_root: &Path) -> Self {
        let path = worlds_root.join(RUN_REGISTRY_FILE_NAME);
        let Ok(raw) = fs::read(&path) else {
            return Self {
                version: 1,
                runs: Vec::new(),
            };
        };
        serde_json::from_slice(&raw).unwrap_or(Self {
            version: 1,
            runs: Vec::new(),
        })
    }

    pub fn save(&self, worlds_root: &Path) -> Result<(), String> {
        fs::create_dir_all(worlds_root).map_err(|e| e.to_string())?;
        let mut copy = self.clone();
        copy.version = 1;
        let bytes = serde_json::to_vec_pretty(&copy).map_err(|e| e.to_string())?;
        durable_atomic_write(&worlds_root.join(RUN_REGISTRY_FILE_NAME), &bytes)
            .map_err(|e| e.to_string())
    }

    pub fn record(&mut self, rec: WorldlineRunRecord) {
        if let Some(existing) = self.runs.iter_mut().find(|r| r.run_id == rec.run_id) {
            *existing = rec;
        } else {
            self.runs.push(rec);
        }
    }

    pub fn runs_for_comparison(&self, cmp_id: &str) -> Vec<&WorldlineRunRecord> {
        self.runs
            .iter()
            .filter(|r| r.comparison_id == cmp_id)
            .collect()
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn save_comparison_manifest(
    worlds_root: &Path,
    cmp: &WorldlineComparison,
) -> Result<(), String> {
    let dir = worlds_root.join(&cmp.id);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let to_cand = |c: &CandidateInfo| CandidateManifest {
        label: c.label,
        root: c.root.clone(),
        session_dir: c.session_dir.clone(),
        head_state_id: c.head_state_id.clone(),
        terminal_id: c.terminal_id.clone(),
        changed_files: c.changed_files.clone(),
    };
    let manifest = ComparisonManifest {
        version: 1,
        id: cmp.id.clone(),
        primary_root: cmp.primary_root.clone(),
        source_git_dir: cmp.source_git_dir.clone(),
        object_format: cmp.object_format.clone(),
        store_dir: cmp.store_dir.clone(),
        store_lifecycle: cmp.store_lifecycle.clone(),
        base_state_id: cmp.base_state_id.clone(),
        candidate_a: to_cand(&cmp.candidate_a),
        candidate_b: to_cand(&cmp.candidate_b),
        created_at_ms: cmp.created_at_ms,
        promoted: cmp.promoted,
        challenge_prompt: cmp.challenge_prompt.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    durable_atomic_write(&dir.join(MANIFEST_FILE_NAME), &bytes).map_err(|e| e.to_string())
}

pub fn load_persisted_comparisons(worlds_root: &Path) -> Vec<WorldlineComparison> {
    let Ok(rd) = fs::read_dir(worlds_root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path().join(MANIFEST_FILE_NAME);
        let Ok(raw) = fs::read(&path) else {
            continue;
        };
        let Ok(m) = serde_json::from_slice::<ComparisonManifest>(&raw) else {
            continue;
        };
        if !m.store_dir.is_dir() || !m.candidate_a.root.is_dir() || !m.candidate_b.root.is_dir() {
            continue;
        }
        let from_cand = |c: CandidateManifest| CandidateInfo {
            label: c.label,
            root: c.root,
            session_dir: c.session_dir,
            head_state_id: c.head_state_id,
            terminal_id: c.terminal_id,
            changed_files: c.changed_files,
        };
        out.push(WorldlineComparison {
            id: m.id,
            primary_root: m.primary_root,
            source_git_dir: m.source_git_dir,
            object_format: m.object_format,
            store_dir: m.store_dir,
            store_lifecycle: m.store_lifecycle,
            base_state_id: m.base_state_id,
            candidate_a: from_cand(m.candidate_a),
            candidate_b: from_cand(m.candidate_b),
            created_at_ms: m.created_at_ms,
            promoted: m.promoted,
            challenge_prompt: m.challenge_prompt,
        });
    }
    out.sort_by_key(|c| c.created_at_ms);
    out
}

/// Fail closed if any file slated for promotion overlaps user-marked Mine paths.
pub fn check_mine_conflicts(
    applied: &[WorldlineChangedFile],
    mine_paths: &BTreeSet<String>,
) -> Vec<String> {
    if mine_paths.is_empty() {
        return Vec::new();
    }
    applied
        .iter()
        .filter(|item| {
            mine_paths.iter().any(|mine| {
                let m = mine.trim_end_matches('/');
                item.rel_path == m || item.rel_path.starts_with(&format!("{m}/"))
            })
        })
        .map(|item| item.rel_path.clone())
        .collect()
}

/// Reject any symlink component (ancestor directory or final path) under `root`.
pub(crate) fn reject_symlinks_under_root(root: &Path, validated_rel: &Path) -> Result<(), String> {
    let mut cur = root.to_path_buf();
    for comp in validated_rel.components() {
        cur.push(comp);
        match fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(format!(
                    "Refusing to traverse or overwrite symlink during promotion: {}",
                    cur.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            Err(e) => return Err(e.to_string()),
        }
    }
    Ok(())
}

/// Stage a crash-safe promotion journal and pre-promotion backups before mutating `primary_root`.
pub fn stage_promotion_journal(
    worlds_root: &Path,
    cmp: &WorldlineComparison,
    label: WorldlineLabel,
    merged_tree: &str,
    applied: &[WorldlineChangedFile],
) -> Result<PromotionJournal, String> {
    let cmp_dir = worlds_root.join(&cmp.id);
    let journal_path = cmp_dir.join(PROMOTION_JOURNAL_FILE_NAME);
    if let Ok(raw) = fs::read(&journal_path)
        && let Ok(existing) = serde_json::from_slice::<PromotionJournal>(&raw)
        && matches!(
            existing.phase,
            PromotionPhase::Staged | PromotionPhase::Applying
        )
    {
        return Err(
            "Uncommitted promotion journal already exists; recover it before starting a new promotion"
                .to_string(),
        );
    }
    let backup_dir = cmp_dir.join("promotion-backups");
    let _ = fs::remove_dir_all(&backup_dir);
    fs::create_dir_all(&backup_dir).map_err(|e| e.to_string())?;

    let mut entries = Vec::with_capacity(applied.len());
    for (idx, item) in applied.iter().enumerate() {
        let rel = validate_rel_path(&item.rel_path).map_err(|e| e.to_string())?;
        reject_symlinks_under_root(&cmp.primary_root, &rel)?;
        let dest = cmp.primary_root.join(&rel);
        let meta = fs::symlink_metadata(&dest).ok();
        let existed_before = meta.is_some();
        let backup_path = if let Some(m) = meta {
            if m.file_type().is_symlink() {
                return Err(format!(
                    "Refusing to overwrite symlink during promotion: {}",
                    item.rel_path
                ));
            }
            if m.is_file() {
                let bpath = backup_dir.join(format!("entry-{idx}.bak"));
                let bytes = fs::read(&dest).map_err(|e| e.to_string())?;
                durable_atomic_write(&bpath, &bytes).map_err(|e| e.to_string())?;
                Some(bpath)
            } else {
                None
            }
        } else {
            None
        };
        entries.push(PromotionJournalEntry {
            rel_path: item.rel_path.clone(),
            status: item.status,
            existed_before,
            backup_path,
            applied: false,
        });
    }

    let journal = PromotionJournal {
        version: 1,
        comparison_id: cmp.id.clone(),
        label,
        primary_root: cmp.primary_root.clone(),
        merged_tree: merged_tree.to_string(),
        phase: PromotionPhase::Staged,
        created_at_ms: now_ms(),
        owner_pid: Some(std::process::id()),
        entries,
    };
    write_promotion_journal(worlds_root, &journal)?;
    Ok(journal)
}

pub fn write_promotion_journal(
    worlds_root: &Path,
    journal: &PromotionJournal,
) -> Result<(), String> {
    let path = worlds_root
        .join(&journal.comparison_id)
        .join(PROMOTION_JOURNAL_FILE_NAME);
    let bytes = serde_json::to_vec_pretty(journal).map_err(|e| e.to_string())?;
    durable_atomic_write(&path, &bytes).map_err(|e| e.to_string())
}

pub fn finalize_promotion_journal(
    worlds_root: &Path,
    journal: &mut PromotionJournal,
) -> Result<(), String> {
    journal.phase = PromotionPhase::Committed;
    write_promotion_journal(worlds_root, journal)?;
    let cmp_dir = worlds_root.join(&journal.comparison_id);
    let _ = fs::remove_dir_all(cmp_dir.join("promotion-backups"));
    let _ = fs::remove_file(cmp_dir.join(PROMOTION_JOURNAL_FILE_NAME));
    Ok(())
}

/// Restore every already-applied entry in `journal` from its pre-promotion backup.
/// Preserves rollback backups until all restores and the `RolledBack` journal write succeed.
pub fn rollback_promotion_journal(
    worlds_root: &Path,
    journal: &mut PromotionJournal,
) -> Result<usize, String> {
    let mut restored = 0usize;
    let mut all_ok = true;
    for entry in journal.entries.iter().rev() {
        if !entry.applied {
            continue;
        }
        let Ok(rel) = validate_rel_path(&entry.rel_path) else {
            all_ok = false;
            continue;
        };
        if reject_symlinks_under_root(&journal.primary_root, &rel).is_err() {
            all_ok = false;
            continue;
        }
        let dest = journal.primary_root.join(rel);
        if entry.existed_before {
            if let Some(bpath) = &entry.backup_path
                && let Ok(bytes) = fs::read(bpath)
            {
                if let Some(parent) = dest.parent()
                    && fs::create_dir_all(parent).is_err()
                {
                    all_ok = false;
                    continue;
                }
                if durable_atomic_write(&dest, &bytes).is_ok() {
                    restored += 1;
                } else {
                    all_ok = false;
                }
            } else {
                all_ok = false;
            }
        } else {
            match fs::remove_file(&dest) {
                Ok(()) => restored += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => all_ok = false,
            }
        }
    }
    if all_ok {
        journal.phase = PromotionPhase::RolledBack;
        write_promotion_journal(worlds_root, journal)?;
        let cmp_dir = worlds_root.join(&journal.comparison_id);
        let _ = fs::remove_dir_all(cmp_dir.join("promotion-backups"));
        Ok(restored)
    } else {
        Err(
            "Rollback could not restore all entries; preserving promotion-backups for recovery"
                .to_string(),
        )
    }
}

/// Scan `<worlds_root>/*/promotion-journal.json` on startup and roll back any
/// interrupted `Staged` / `Applying` promotion crash-safely.
pub fn recover_interrupted_promotions(worlds_root: &Path) -> Vec<PromotionRecoveryReport> {
    if !worlds_root.is_dir() {
        return Vec::new();
    }
    let Ok(Some(_promo_lock)) = try_lock_promotions(worlds_root) else {
        return Vec::new();
    };
    let Ok(rd) = fs::read_dir(worlds_root) else {
        return Vec::new();
    };
    let mut reports = Vec::new();
    for ent in rd.flatten() {
        let jpath = ent.path().join(PROMOTION_JOURNAL_FILE_NAME);
        let Ok(raw) = fs::read(&jpath) else {
            continue;
        };
        let Ok(mut journal) = serde_json::from_slice::<PromotionJournal>(&raw) else {
            continue;
        };
        match journal.phase {
            PromotionPhase::Staged | PromotionPhase::Applying => {
                if journal.owner_pid.is_some_and(selt_shared::is_pid_alive) {
                    continue;
                }
                // Treat every entry as potentially touched when recovering after an unclean crash.
                for e in &mut journal.entries {
                    e.applied = true;
                }
                match rollback_promotion_journal(worlds_root, &mut journal) {
                    Ok(restored) => {
                        let _ = fs::remove_file(&jpath);
                        reports.push(PromotionRecoveryReport {
                            comparison_id: journal.comparison_id,
                            action: "rolled-back".to_string(),
                            restored_files: restored,
                        });
                    }
                    Err(_) => {
                        reports.push(PromotionRecoveryReport {
                            comparison_id: journal.comparison_id,
                            action: "rollback-incomplete".to_string(),
                            restored_files: 0,
                        });
                    }
                }
            }
            PromotionPhase::Committed | PromotionPhase::RolledBack => {
                let _ = fs::remove_dir_all(ent.path().join("promotion-backups"));
                let _ = fs::remove_file(&jpath);
                reports.push(PromotionRecoveryReport {
                    comparison_id: journal.comparison_id,
                    action: "cleaned-up".to_string(),
                    restored_files: 0,
                });
            }
        }
    }
    reports
}

/// Preserve executable permission bit from candidate file onto promoted file (Unix).
pub fn preserve_candidate_mode(candidate_file: &Path, promoted_file: &Path) {
    #[cfg(unix)]
    {
        if let Ok(src_meta) = fs::symlink_metadata(candidate_file)
            && src_meta.is_file()
        {
            let mode = src_meta.permissions().mode() & 0o777;
            if mode & 0o111 != 0 {
                let _ = fs::set_permissions(promoted_file, fs::Permissions::from_mode(mode));
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (candidate_file, promoted_file);
    }
}

/// Export a complete disk bundle (`patch.diff`, `summary.md`, `skipped.txt`) for a candidate.
pub fn write_export_bundle_to_disk(
    worlds_root: &Path,
    cmp: &WorldlineComparison,
    label: WorldlineLabel,
    patch: &str,
    skipped: &[String],
) -> Result<PathBuf, String> {
    let bundle_dir = worlds_root.join(&cmp.id).join("exports").join(format!(
        "candidate-{}-{}",
        label.as_str(),
        now_ms()
    ));
    fs::create_dir_all(&bundle_dir).map_err(|e| e.to_string())?;

    durable_atomic_write(&bundle_dir.join("patch.diff"), patch.as_bytes())
        .map_err(|e| e.to_string())?;

    let cand = cmp.candidate(label);
    let mut summary = format!(
        "# Worldline Export: {} (Candidate {})\n\n- Primary root: `{}`\n- Base state: `{}`\n- Head state: `{}`\n- Changed files ({}):\n",
        cmp.id,
        label.as_str(),
        cmp.primary_root.display(),
        cmp.base_state_id,
        cand.head_state_id,
        cand.changed_files.len()
    );
    for f in &cand.changed_files {
        summary.push_str(&format!("  - [{}] `{}`\n", f.status.badge(), f.rel_path));
    }
    if let Some(prompt) = &cmp.challenge_prompt {
        summary.push_str(&format!("\n## Challenge Prompt\n\n{prompt}\n"));
    }
    durable_atomic_write(&bundle_dir.join("summary.md"), summary.as_bytes())
        .map_err(|e| e.to_string())?;

    let skipped_body = if skipped.is_empty() {
        String::new()
    } else {
        format!("{}\n", skipped.join("\n"))
    };
    durable_atomic_write(&bundle_dir.join("skipped.txt"), skipped_body.as_bytes())
        .map_err(|e| e.to_string())?;

    Ok(bundle_dir)
}
