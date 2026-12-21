//! Worldlines A/B candidate isolation, 3-way merge promotion, patch export,
//! and core session bundle forking (`v0.1.80:electron/worldlines/*`, `session-fork.ts`).
//!
//! All Git/snapshot operations delegate directly to `crates/selt-core` in-process
//! (`selt_core::dispatch`) — zero `git` CLI spawning and zero UI-thread blocking.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use selt_shared::durable_write::durable_atomic_write;
use selt_shared::review_hunk::compute_review_hunks;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::workspace::validate_rel_path;
use crate::worldline_journal::{
    PromotionPhase, PromotionRecoveryReport, RunRegistry, WorldlineRunRecord, check_mine_conflicts,
    finalize_promotion_journal, load_persisted_comparisons, preserve_candidate_mode,
    recover_interrupted_promotions, reject_symlinks_under_root, rollback_promotion_journal,
    save_comparison_manifest, stage_promotion_journal, try_lock_promotions,
    write_export_bundle_to_disk, write_promotion_journal,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WorldlineLabel {
    A,
    B,
}

impl WorldlineLabel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorldlineFileStatus {
    Created,
    Modified,
    Deleted,
}

impl WorldlineFileStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Created => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorldlineChangedFile {
    pub rel_path: String,
    pub status: WorldlineFileStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateInfo {
    pub label: WorldlineLabel,
    pub root: PathBuf,
    pub session_dir: Option<PathBuf>,
    pub head_state_id: String,
    pub terminal_id: Option<String>,
    pub changed_files: Vec<WorldlineChangedFile>,
}

#[derive(Debug, Clone)]
pub struct WorldlineComparison {
    pub id: String,
    pub primary_root: PathBuf,
    pub source_git_dir: PathBuf,
    pub object_format: String,
    pub store_dir: PathBuf,
    pub store_lifecycle: Map<String, Value>,
    pub base_state_id: String,
    pub candidate_a: CandidateInfo,
    pub candidate_b: CandidateInfo,
    pub created_at_ms: u64,
    pub promoted: Option<WorldlineLabel>,
    pub challenge_prompt: Option<String>,
}

impl WorldlineComparison {
    pub fn candidate(&self, label: WorldlineLabel) -> &CandidateInfo {
        match label {
            WorldlineLabel::A => &self.candidate_a,
            WorldlineLabel::B => &self.candidate_b,
        }
    }

    pub fn candidate_mut(&mut self, label: WorldlineLabel) -> &mut CandidateInfo {
        match label {
            WorldlineLabel::A => &mut self.candidate_a,
            WorldlineLabel::B => &mut self.candidate_b,
        }
    }

    fn store_payload(&self, extra: Value) -> Value {
        let mut obj = Map::new();
        obj.insert(
            "storeDir".to_string(),
            json!(self.store_dir.to_string_lossy().to_string()),
        );
        obj.insert(
            "sourceRoot".to_string(),
            json!(self.primary_root.to_string_lossy().to_string()),
        );
        obj.insert(
            "sourceGitDir".to_string(),
            json!(self.source_git_dir.to_string_lossy().to_string()),
        );
        obj.insert("objectFormat".to_string(), json!(self.object_format));
        for (k, v) in &self.store_lifecycle {
            obj.insert(k.clone(), v.clone());
        }
        if let Some(map) = extra.as_object() {
            for (k, v) in map {
                obj.insert(k.clone(), v.clone());
            }
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromoteOutcome {
    pub comparison_id: String,
    pub label: WorldlineLabel,
    pub merged_tree: String,
    pub applied_files: Vec<WorldlineChangedFile>,
}

/// Manages active Worldline A/B pairs backed by `selt-core` snapshot stores.
pub struct WorldlineManager {
    worlds_root: PathBuf,
    comparisons: BTreeMap<String, WorldlineComparison>,
    run_registry: RunRegistry,
    recovery_reports: Vec<PromotionRecoveryReport>,
}

impl WorldlineManager {
    /// Load persisted comparisons and run registry without triggering promotion recovery.
    /// Background workers should always use this constructor so live promotions are untouched.
    pub fn new(data_dir: PathBuf) -> Self {
        Self::load_inner(data_dir, false)
    }

    /// Startup constructor that recovers any interrupted promotion journals before loading state.
    pub fn open_with_recovery(data_dir: PathBuf) -> Self {
        Self::load_inner(data_dir, true)
    }

    fn load_inner(data_dir: PathBuf, recover: bool) -> Self {
        let worlds_root = data_dir.join("worlds");
        let recovery_reports = if recover {
            recover_interrupted_promotions(&worlds_root)
        } else {
            Vec::new()
        };
        let mut comparisons = BTreeMap::new();
        for cmp in load_persisted_comparisons(&worlds_root) {
            comparisons.insert(cmp.id.clone(), cmp);
        }
        let run_registry = RunRegistry::load(&worlds_root);
        Self {
            worlds_root,
            comparisons,
            run_registry,
            recovery_reports,
        }
    }

    pub fn worlds_root(&self) -> &Path {
        &self.worlds_root
    }

    pub fn run_registry(&self) -> &RunRegistry {
        &self.run_registry
    }

    pub fn take_recovery_reports(&mut self) -> Vec<PromotionRecoveryReport> {
        std::mem::take(&mut self.recovery_reports)
    }

    pub fn comparisons(&self) -> Vec<&WorldlineComparison> {
        self.comparisons.values().collect()
    }

    pub fn comparisons_for_project(&self, primary_root: &Path) -> Vec<&WorldlineComparison> {
        self.comparisons
            .values()
            .filter(|c| c.primary_root == primary_root)
            .collect()
    }

    pub fn comparison(&self, id: &str) -> Option<&WorldlineComparison> {
        self.comparisons.get(id)
    }

    pub fn seed_demo_comparison(&mut self, comparison: WorldlineComparison) {
        self.comparisons.insert(comparison.id.clone(), comparison);
    }

    pub fn set_candidate_terminal(
        &mut self,
        cmp_id: &str,
        label: WorldlineLabel,
        terminal_id: String,
    ) {
        if let Some(cmp) = self.comparisons.get_mut(cmp_id) {
            cmp.candidate_mut(label).terminal_id = Some(terminal_id);
            let _ = save_comparison_manifest(&self.worlds_root, cmp);
        }
    }

    /// Start an A/B Challenge with an explicit prompt, persistent independent sessions,
    /// and `RunRegistry` entries for both Candidate A and Candidate B.
    pub fn start_challenge(
        &mut self,
        primary_root: &Path,
        prompt: &str,
        source_session_dir: Option<&Path>,
        through_seq: Option<u64>,
    ) -> Result<WorldlineComparison, String> {
        let trimmed = prompt.trim();
        let prompt_opt = (!trimmed.is_empty()).then(|| trimmed.to_string());
        self.fork_comparison_inner(
            primary_root,
            source_session_dir,
            through_seq,
            prompt_opt,
            true,
        )
    }

    /// Fork `primary_root` into an isolated A/B candidate pair using `selt-core`.
    pub fn fork_comparison(
        &mut self,
        primary_root: &Path,
        source_session_dir: Option<&Path>,
        through_seq: Option<u64>,
    ) -> Result<WorldlineComparison, String> {
        self.fork_comparison_inner(primary_root, source_session_dir, through_seq, None, false)
    }

    fn fork_comparison_inner(
        &mut self,
        primary_root: &Path,
        source_session_dir: Option<&Path>,
        through_seq: Option<u64>,
        challenge_prompt: Option<String>,
        ensure_independent_sessions: bool,
    ) -> Result<WorldlineComparison, String> {
        let canon_root = fs::canonicalize(primary_root)
            .map_err(|e| format!("cannot resolve project root: {e}"))?;
        let root_str = canon_root.to_string_lossy().to_string();

        let common = selt_core::dispatch("git-common-dir", &json!({ "root": root_str }))?;
        let git_dir_raw = common
            .get("gitDir")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "Worldlines require a Git repository in the active project folder".to_string()
            })?;
        let source_git_dir = if Path::new(git_dir_raw).is_absolute() {
            PathBuf::from(git_dir_raw)
        } else {
            canon_root.join(git_dir_raw)
        };
        let source_git_dir = fs::canonicalize(&source_git_dir).unwrap_or(source_git_dir);

        let fmt_res = selt_core::dispatch("git-object-format", &json!({ "root": root_str }))?;
        let object_format = fmt_res
            .get("format")
            .and_then(Value::as_str)
            .unwrap_or("sha1")
            .to_string();

        let cmp_id = format!("wl-{}", &Uuid::new_v4().simple().to_string()[..10]);
        let cmp_dir = self.worlds_root.join(&cmp_id);
        let store_dir = cmp_dir.join("store");
        fs::create_dir_all(&cmp_dir)
            .map_err(|e| format!("failed to create worldline directory: {e}"))?;

        let created = selt_core::dispatch(
            "store-create",
            &json!({
                "storeDir": store_dir.to_string_lossy().to_string(),
                "sourceGitDir": source_git_dir.to_string_lossy().to_string(),
                "objectFormat": object_format,
            }),
        )?;
        let mut store_lifecycle = Map::new();
        if let Some(obj) = created.as_object() {
            for (k, v) in obj {
                if k.starts_with("store") {
                    store_lifecycle.insert(k.clone(), v.clone());
                }
            }
        }

        let mut dummy = WorldlineComparison {
            id: cmp_id.clone(),
            primary_root: canon_root.clone(),
            source_git_dir: source_git_dir.clone(),
            object_format,
            store_dir: store_dir.clone(),
            store_lifecycle,
            base_state_id: String::new(),
            candidate_a: CandidateInfo {
                label: WorldlineLabel::A,
                root: cmp_dir.join("A"),
                session_dir: None,
                head_state_id: String::new(),
                terminal_id: None,
                changed_files: Vec::new(),
            },
            candidate_b: CandidateInfo {
                label: WorldlineLabel::B,
                root: cmp_dir.join("B"),
                session_dir: None,
                head_state_id: String::new(),
                terminal_id: None,
                changed_files: Vec::new(),
            },
            created_at_ms: now_ms(),
            promoted: None,
            challenge_prompt: challenge_prompt.clone(),
        };

        let captured = selt_core::dispatch(
            "capture",
            &dummy.store_payload(json!({
                "head": Value::Null,
                "parentCommit": Value::Null,
            })),
        )?;
        let base_state_id = captured
            .pointer("/state/commit")
            .and_then(Value::as_str)
            .ok_or_else(|| "capture did not return a state commit".to_string())?
            .to_string();
        dummy.base_state_id = base_state_id.clone();

        for label in [WorldlineLabel::A, WorldlineLabel::B] {
            let cand_root = cmp_dir.join(label.as_str());
            fs::create_dir_all(&cand_root)
                .map_err(|e| format!("failed to create candidate {} dir: {e}", label.as_str()))?;
            let cand_root = fs::canonicalize(&cand_root).unwrap_or(cand_root);
            let identity = dir_identity_json(&cand_root)?;
            let bound = selt_core::dispatch(
                "promotion-bound-open-directory",
                &json!({
                    "path": cand_root.to_string_lossy().to_string(),
                    "expectedIdentity": identity,
                }),
            )?;
            let capability = bound
                .pointer("/result/capability")
                .cloned()
                .unwrap_or(Value::Null);
            selt_core::dispatch(
                "template",
                &dummy.store_payload(json!({
                    "stateId": base_state_id,
                    "targetDir": cand_root.to_string_lossy().to_string(),
                    "sourceObjectsDir": source_git_dir.join("objects").to_string_lossy().to_string(),
                    "boundRootIdentity": identity,
                    "boundRootCapability": capability,
                })),
            )?;
            let sess_dir = if let Some(src_sess) = source_session_dir {
                let dst_sess = cmp_dir.join("sessions").join(label.as_str());
                fork_session_bundle(src_sess, &dst_sess, through_seq)?;
                Some(dst_sess)
            } else if ensure_independent_sessions {
                let dst_sess = cmp_dir.join("sessions").join(label.as_str());
                fs::create_dir_all(dst_sess.join("current"))
                    .map_err(|e| format!("create independent session dir: {e}"))?;
                Some(dst_sess)
            } else {
                None
            };
            let cand = dummy.candidate_mut(label);
            cand.root = cand_root;
            cand.head_state_id = base_state_id.clone();
            cand.session_dir = sess_dir.clone();
            self.run_registry.record(WorldlineRunRecord {
                run_id: format!("{cmp_id}-{}", label.as_str()),
                comparison_id: cmp_id.clone(),
                label,
                prompt: challenge_prompt.clone(),
                session_dir: sess_dir,
                created_at_ms: dummy.created_at_ms,
                status: "active".to_string(),
            });
        }

        save_comparison_manifest(&self.worlds_root, &dummy)?;
        let _ = self.run_registry.save(&self.worlds_root);
        self.comparisons.insert(cmp_id.clone(), dummy.clone());
        Ok(dummy)
    }

    /// Re-capture candidate A & B working trees and refresh their changed-file lists.
    pub fn refresh_comparison(&mut self, cmp_id: &str) -> Result<WorldlineComparison, String> {
        let cmp = self
            .comparisons
            .get_mut(cmp_id)
            .ok_or_else(|| format!("unknown worldline comparison: {cmp_id}"))?;
        let base_id = cmp.base_state_id.clone();
        for label in [WorldlineLabel::A, WorldlineLabel::B] {
            let cand_root = cmp.candidate(label).root.clone();
            let head_id = capture_directory_state(cmp, &cand_root, Some(&base_id))?;
            let changes = diff_states(cmp, &base_id, &head_id)?;
            let cand = cmp.candidate_mut(label);
            cand.head_state_id = head_id;
            cand.changed_files = changes;
        }
        let cloned = cmp.clone();
        let _ = save_comparison_manifest(&self.worlds_root, &cloned);
        Ok(cloned)
    }

    /// Diff candidate A head against candidate B head.
    pub fn diff_ab(&mut self, cmp_id: &str) -> Result<Vec<WorldlineChangedFile>, String> {
        let cmp = self.refresh_comparison(cmp_id)?;
        diff_states(
            &cmp,
            &cmp.candidate_a.head_state_id,
            &cmp.candidate_b.head_state_id,
        )
    }

    /// Read a UTF-8 file snapshot from a captured state commit inside the comparison store.
    pub fn read_state_file(
        &self,
        cmp_id: &str,
        state_id: &str,
        rel_path: &str,
    ) -> Result<Option<String>, String> {
        let cmp = self
            .comparisons
            .get(cmp_id)
            .ok_or_else(|| format!("unknown worldline comparison: {cmp_id}"))?;
        read_state_blob_utf8(cmp, state_id, rel_path)
    }

    /// Export a unified diff patch for candidate `label` relative to `base_state_id`.
    pub fn export_patch(&mut self, cmp_id: &str, label: WorldlineLabel) -> Result<String, String> {
        let cmp = self.refresh_comparison(cmp_id)?;
        let cand = cmp.candidate(label);
        let mut patch = String::new();
        for changed in &cand.changed_files {
            let before = read_state_blob_utf8(&cmp, &cmp.base_state_id, &changed.rel_path)?
                .unwrap_or_default();
            let after = read_state_blob_utf8(&cmp, &cand.head_state_id, &changed.rel_path)?
                .unwrap_or_default();
            patch.push_str(&format!(
                "--- a/{}\n+++ b/{}\n",
                changed.rel_path, changed.rel_path
            ));
            for h in compute_review_hunks(&before, &after) {
                patch.push_str(&format!(
                    "@@ -{},{} +{},{} @@\n",
                    h.spec.original_start_line_number,
                    h.original_lines.len(),
                    h.spec.modified_start_line_number,
                    h.modified_lines.len()
                ));
                for l in &h.original_lines {
                    patch.push_str(&format!("-{l}\n"));
                }
                for l in &h.modified_lines {
                    patch.push_str(&format!("+{l}\n"));
                }
            }
        }
        Ok(patch)
    }

    /// Export a real disk bundle (`patch.diff`, `summary.md`, `skipped.txt`) for `label`.
    pub fn export_bundle(
        &mut self,
        cmp_id: &str,
        label: WorldlineLabel,
    ) -> Result<PathBuf, String> {
        let patch = self.export_patch(cmp_id, label)?;
        let cmp = self
            .comparisons
            .get(cmp_id)
            .ok_or_else(|| format!("unknown worldline comparison: {cmp_id}"))?;
        write_export_bundle_to_disk(&self.worlds_root, cmp, label, &patch, &[])
    }

    /// 3-way merge winning candidate `label` with current primary tree and apply via
    /// crash-safe Promotion Journal. Fails closed on merge conflicts or Mine overlaps.
    pub fn promote_candidate(
        &mut self,
        cmp_id: &str,
        label: WorldlineLabel,
    ) -> Result<PromoteOutcome, String> {
        self.promote_candidate_checked(cmp_id, label, &BTreeSet::new(), true)
    }

    pub fn promote_candidate_checked(
        &mut self,
        cmp_id: &str,
        label: WorldlineLabel,
        mine_paths: &BTreeSet<String>,
        allow_mine: bool,
    ) -> Result<PromoteOutcome, String> {
        let cmp = self.refresh_comparison(cmp_id)?;
        let primary_head =
            capture_directory_state(&cmp, &cmp.primary_root, Some(&cmp.base_state_id))?;
        let cand_head = cmp.candidate(label).head_state_id.clone();
        let cand_root = cmp.candidate(label).root.clone();

        let merge_res = selt_core::dispatch(
            "merge3",
            &cmp.store_payload(json!({
                "ours": primary_head,
                "theirs": cand_head,
            })),
        )?;
        let res_obj = merge_res
            .get("result")
            .ok_or_else(|| "merge3 returned malformed response".to_string())?;
        if res_obj.get("ok").and_then(Value::as_bool) != Some(true) {
            let conflicts: Vec<String> = res_obj
                .get("conflicts")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            return Err(format!(
                "Promote blocked by merge conflict(s): {}",
                conflicts.join(", ")
            ));
        }
        let merged_tree = res_obj
            .get("tree")
            .and_then(Value::as_str)
            .ok_or_else(|| "merge3 did not return a merged tree id".to_string())?
            .to_string();

        let applied = diff_states(&cmp, &primary_head, &merged_tree)?;
        if !allow_mine {
            let hits = check_mine_conflicts(&applied, mine_paths);
            if !hits.is_empty() {
                return Err(format!(
                    "Promote touches Mine-protected file(s): {} (confirm to override)",
                    hits.join(", ")
                ));
            }
        }

        let _promo_lock = try_lock_promotions(&self.worlds_root)?.ok_or_else(|| {
            "Another Worldline promotion or recovery is already in progress".to_string()
        })?;
        let mut journal =
            stage_promotion_journal(&self.worlds_root, &cmp, label, &merged_tree, &applied)?;
        journal.phase = PromotionPhase::Applying;
        write_promotion_journal(&self.worlds_root, &journal)?;

        for (idx, item) in applied.iter().enumerate() {
            let step: Result<(), String> = (|| {
                let rel = validate_rel_path(&item.rel_path).map_err(|e| e.to_string())?;
                reject_symlinks_under_root(&cmp.primary_root, &rel)?;
                let dest = cmp.primary_root.join(&rel);
                match item.status {
                    WorldlineFileStatus::Deleted => match fs::remove_file(&dest) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("failed to remove {}: {e}", item.rel_path)),
                    },
                    WorldlineFileStatus::Created | WorldlineFileStatus::Modified => {
                        let bytes = read_state_blob_bytes(&cmp, &merged_tree, &item.rel_path)?
                            .ok_or_else(|| format!("merged blob missing for {}", item.rel_path))?;
                        if let Some(parent) = dest.parent() {
                            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                        }
                        durable_atomic_write(&dest, &bytes).map_err(|e| e.to_string())?;
                        preserve_candidate_mode(&cand_root.join(&rel), &dest);
                    }
                }
                Ok(())
            })();
            if let Err(err) = step {
                let _ = rollback_promotion_journal(&self.worlds_root, &mut journal);
                return Err(format!("Promote rolled back after error: {err}"));
            }
            if let Some(ent) = journal.entries.get_mut(idx) {
                ent.applied = true;
            }
        }
        finalize_promotion_journal(&self.worlds_root, &mut journal)?;

        if let Some(stored) = self.comparisons.get_mut(cmp_id) {
            stored.promoted = Some(label);
            let _ = save_comparison_manifest(&self.worlds_root, stored);
        }
        Ok(PromoteOutcome {
            comparison_id: cmp_id.to_string(),
            label,
            merged_tree,
            applied_files: applied,
        })
    }

    /// Returns `true` if `terminal_id` belongs to any active Worldline candidate.
    pub fn is_candidate_terminal(&self, terminal_id: &str) -> bool {
        self.comparisons.values().any(|cmp| {
            cmp.candidate_a.terminal_id.as_deref() == Some(terminal_id)
                || cmp.candidate_b.terminal_id.as_deref() == Some(terminal_id)
        })
    }

    /// Destroy the snapshot store and remove isolated candidate directories.
    pub fn discard_comparison(&mut self, cmp_id: &str) -> Result<(), String> {
        let cmp = self
            .comparisons
            .remove(cmp_id)
            .ok_or_else(|| format!("unknown worldline comparison: {cmp_id}"))?;
        let _ = selt_core::dispatch("store-destroy", &cmp.store_payload(json!({})));
        let cmp_dir = self.worlds_root.join(cmp_id);
        if cmp_dir.exists() {
            fs::remove_dir_all(&cmp_dir)
                .map_err(|e| format!("failed to remove worldline dir: {e}"))?;
        }
        Ok(())
    }
}

/// Fork a core session bundle directory (`current/*.jsonl`) up to `through_seq`
/// (`v0.1.80:session-fork.ts`), returning the number of retained JSONL records.
pub fn fork_session_bundle(
    src_bundle_dir: &Path,
    dst_bundle_dir: &Path,
    through_seq: Option<u64>,
) -> Result<usize, String> {
    // Accept either the bundle directory (`<id>`) or a file path inside `<id>/current/session.jsonl`.
    let resolved_src = if src_bundle_dir.is_file()
        && src_bundle_dir
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|s| s.to_str())
            == Some("current")
    {
        src_bundle_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(src_bundle_dir)
    } else {
        src_bundle_dir
    };
    let src_current = resolved_src.join("current");
    let dst_current = dst_bundle_dir.join("current");
    fs::create_dir_all(&dst_current).map_err(|e| format!("create forked session dir: {e}"))?;
    if !src_current.is_dir() {
        return Ok(0);
    }

    let mut segs: Vec<PathBuf> = fs::read_dir(&src_current)
        .map_err(|e| format!("read session dir: {e}"))?
        .filter_map(|e| e.ok().map(|ent| ent.path()))
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .collect();
    // Sort `part-NNNNNN.jsonl` segments before `session.jsonl` (active segment last).
    segs.sort_by(|a, b| {
        let a_active = a.file_name().and_then(|s| s.to_str()) == Some("session.jsonl");
        let b_active = b.file_name().and_then(|s| s.to_str()) == Some("session.jsonl");
        a_active.cmp(&b_active).then_with(|| a.cmp(b))
    });

    let mut kept_lines = Vec::new();
    for seg in segs {
        let raw = fs::read_to_string(&seg).map_err(|e| format!("read segment: {e}"))?;
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(limit) = through_seq
                && let Ok(val) = serde_json::from_str::<Value>(trimmed)
                && let Some(seq) = val.get("storageSeq").and_then(Value::as_u64)
                && seq > limit
            {
                continue;
            }
            kept_lines.push(trimmed.to_string());
        }
    }

    let count = kept_lines.len();
    if !kept_lines.is_empty() {
        let mut body = kept_lines.join("\n");
        body.push('\n');
        // Write canonical `session.jsonl` so `selt-agent::SessionBundle::list_segments` replays it.
        durable_atomic_write(&dst_current.join("session.jsonl"), body.as_bytes())
            .map_err(|e| format!("write forked session segment: {e}"))?;
    }
    let src_images = resolved_src.join("images");
    if src_images.is_dir() {
        let dst_images = dst_bundle_dir.join("images");
        if fs::create_dir_all(&dst_images).is_ok()
            && let Ok(rd) = fs::read_dir(&src_images)
        {
            for ent in rd.flatten() {
                let path = ent.path();
                if path.is_file()
                    && let Some(name) = path.file_name()
                {
                    let _ = fs::copy(&path, dst_images.join(name));
                }
            }
        }
    }
    Ok(count)
}

fn capture_directory_state(
    cmp: &WorldlineComparison,
    dir: &Path,
    parent_commit: Option<&str>,
) -> Result<String, String> {
    let git_dir = if dir == cmp.primary_root {
        cmp.source_git_dir.clone()
    } else {
        dir.join(".git")
    };
    let res = selt_core::dispatch(
        "capture",
        &cmp.store_payload(json!({
            "captureRoot": dir.to_string_lossy().to_string(),
            "captureGitDir": git_dir.to_string_lossy().to_string(),
            "head": Value::Null,
            "parentCommit": parent_commit,
        })),
    )?;
    res.pointer("/state/commit")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| "capture did not return a state commit".to_string())
}

fn diff_states(
    cmp: &WorldlineComparison,
    state_a: &str,
    state_b: &str,
) -> Result<Vec<WorldlineChangedFile>, String> {
    let res = selt_core::dispatch(
        "diff-tree",
        &cmp.store_payload(json!({
            "stateA": state_a,
            "stateB": state_b,
        })),
    )?;
    let mut out = Vec::new();
    if let Some(arr) = res.get("changes").and_then(Value::as_array) {
        for item in arr {
            let Some(rel_path) = item.get("relPath").and_then(Value::as_str) else {
                continue;
            };
            let status = match item.get("status").and_then(Value::as_str) {
                Some("created") => WorldlineFileStatus::Created,
                Some("deleted") => WorldlineFileStatus::Deleted,
                _ => WorldlineFileStatus::Modified,
            };
            out.push(WorldlineChangedFile {
                rel_path: rel_path.to_string(),
                status,
            });
        }
    }
    Ok(out)
}

fn read_state_blob_bytes(
    cmp: &WorldlineComparison,
    state_id: &str,
    rel_path: &str,
) -> Result<Option<Vec<u8>>, String> {
    let res = selt_core::dispatch(
        "read-blob",
        &cmp.store_payload(json!({
            "stateId": state_id,
            "relPath": rel_path,
        })),
    )?;
    let Some(b64) = res.get("content").and_then(Value::as_str) else {
        return Ok(None);
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("decode blob base64: {e}"))?;
    Ok(Some(bytes))
}

fn read_state_blob_utf8(
    cmp: &WorldlineComparison,
    state_id: &str,
    rel_path: &str,
) -> Result<Option<String>, String> {
    let Some(bytes) = read_state_blob_bytes(cmp, state_id, rel_path)? else {
        return Ok(None);
    };
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

fn dir_identity_json(path: &Path) -> Result<Value, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("stat candidate dir failed: {e}"))?;
    #[cfg(unix)]
    {
        Ok(json!({
            "dev": meta.dev().to_string(),
            "ino": meta.ino().to_string(),
        }))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        Err("Worldlines descriptor binding requires Unix metadata".to_string())
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
