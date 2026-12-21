//! Session Timeline & Change Review domain store (`v0.1.80:timeline.ts`,
//! `electron/main/change-review.ts`, `electron/review-revert.ts`).
//!
//! Tracks per-terminal timeline dots (capped at `MAX_TIMELINE_EVENTS = 400`),
//! pre-run file baselines captured before edits, lazy/in-memory file snapshots,
//! and fail-closed per-hunk and whole-file Accept / Revert / Undo operations.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, File};
use std::io::Read;
use std::path::Path;

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::review_hunk::{
    HunkDirection, ReviewHunkSpec, ReviewHunkView, apply_hunk_replacement, compute_review_hunks,
};
use selt_shared::{now_ms, reject_symlinks_under_root};
use sha2::{Digest, Sha256};

use crate::sidecar::{SidecarEvent, SidecarEventKind};
use crate::workspace::validate_rel_path;

pub const MAX_TIMELINE_EVENTS: usize = 400;
const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;
const TOOL_CHANGE_DEDUP_MS: u64 = 1500;
const CHANGE_BURST_MS: u64 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimelineEventKind {
    AgentStart {
        run_id: Option<String>,
    },
    AgentSettled {
        outcome: Option<String>,
    },
    Tool {
        name: String,
        rel_path: Option<String>,
        ok: bool,
    },
    DiskChange {
        rel_path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimelineEvent {
    pub seq: u64,
    pub timestamp_ms: u64,
    pub terminal_id: String,
    pub kind: TimelineEventKind,
    pub snapshot_content: Option<String>,
    pub state_id: Option<String>,
    /// Optional attribution for delegated edits (child sub-session title or `bg-N` run id).
    pub source_label: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewFileStatus {
    Created,
    Modified,
    Deleted,
}

impl ReviewFileStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Created => "A",
            Self::Modified => "M",
            Self::Deleted => "D",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedFile {
    pub rel_path: String,
    pub status: ReviewFileStatus,
    /// `None` when the file did not exist before the run (newly created).
    pub baseline: Option<String>,
    pub last_modified_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkAcceptOutcome {
    pub baseline: String,
    pub fully_accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HunkRevertOutcome {
    pub next_disk: String,
    pub fully_reverted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRevertOutcome {
    pub rel_path: String,
    /// Previous disk content before revert (used to offer 1-click Undo).
    pub previous_disk: Option<String>,
    /// Pre-run baseline active before revert (restored on Undo).
    pub baseline: Option<String>,
}

/// Ownership scope for Change Review state.
///
/// Session Timeline dots remain strictly per-terminal (`by_terminal[tid]`), while
/// Change Review is owned once per working tree: either a shared project tree
/// (root session, sub-sessions, subagents, external CLIs, and Git status) or an
/// isolated Worldline candidate terminal.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ReviewScope {
    Project(String),
    Terminal(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitReviewEntry {
    pub rel_path: String,
    pub status: ReviewFileStatus,
    pub head_text: Option<String>,
    pub disk_text: Option<String>,
    pub disk_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitReviewSnapshot {
    pub is_repo: bool,
    pub changes: Vec<GitReviewEntry>,
}

/// Query working-tree modified/created/deleted text files and bounded `HEAD` baselines
/// via `selt-core` (`git2` native, zero `git` CLI).
pub fn scan_git_review_status(root: &Path) -> GitReviewSnapshot {
    let Ok(val) = selt_core::dispatch("repo-review-status", &serde_json::json!({ "root": root }))
    else {
        return GitReviewSnapshot {
            is_repo: false,
            changes: Vec::new(),
        };
    };
    let is_repo = val.get("isRepo").and_then(|v| v.as_bool()).unwrap_or(false);
    if !is_repo {
        return GitReviewSnapshot {
            is_repo: false,
            changes: Vec::new(),
        };
    }
    let changes = val
        .get("changes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let rel_path = item.get("relPath")?.as_str()?.to_string();
                    let status = match item.get("status").and_then(|v| v.as_str()) {
                        Some("created") => ReviewFileStatus::Created,
                        Some("deleted") => ReviewFileStatus::Deleted,
                        _ => ReviewFileStatus::Modified,
                    };
                    let head_text = item
                        .get("headText")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    let disk_text = item
                        .get("diskText")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    let disk_sha256 = Some(content_sha256_hex(
                        disk_text.as_deref().unwrap_or("").as_bytes(),
                    ));
                    Some(GitReviewEntry {
                        rel_path,
                        status,
                        head_text,
                        disk_text,
                        disk_sha256,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    GitReviewSnapshot { is_repo, changes }
}

const MAX_LAST_SNAPSHOT_ENTRIES: usize = 256;
const MAX_LAST_SNAPSHOT_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
enum BaselineState {
    /// Confirmed absent before the edit (pre-edit `NotFound` or untracked in Git).
    Created,
    /// Confirmed pre-edit / `HEAD` text content.
    Existing(String),
    /// Mutated without a verified pre-edit baseline (must not fabricate `Created`,
    /// yields to Git `HEAD` on reconcile, and refuses destructive revert).
    Unknown,
}

impl BaselineState {
    fn from_option(opt: Option<String>) -> Self {
        match opt {
            Some(text) => Self::Existing(text),
            None => Self::Created,
        }
    }

    fn to_option(&self) -> Option<String> {
        match self {
            Self::Existing(text) => Some(text.clone()),
            Self::Created | Self::Unknown => None,
        }
    }

    fn is_known(&self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

#[derive(Default)]
struct ReviewScopeState {
    /// `rel_path -> pre-run baseline state`.
    baselines: BTreeMap<String, BaselineState>,
    modified: BTreeMap<String, ReviewedFile>,
    /// `rel_path -> disk_sha256` explicitly accepted by the user so Git polling keeps
    /// accepted files hidden until edited again or committed.
    accepted_hashes: BTreeMap<String, String>,
    /// Paths currently tracked from Git working-tree reconciliation.
    git_backed_paths: BTreeSet<String>,
}

#[derive(Default)]
struct TerminalTimelineState {
    next_seq: u64,
    events: VecDeque<TimelineEvent>,
    /// Timestamp of the last mutating tool call per `rel_path` (`TOOL_CHANGE_DEDUP_MS`).
    last_tool_at: BTreeMap<String, u64>,
    /// Active mutating tool refcount per normalized `rel_path` while executing.
    in_flight_mutating: BTreeMap<String, usize>,
    /// Last recorded snapshot content per `rel_path` to suppress duplicate/no-op watcher echoes.
    last_snapshot_by_path: BTreeMap<String, Option<String>>,
    /// Insertion order for bounded FIFO eviction of `last_snapshot_by_path`.
    last_snapshot_order: VecDeque<String>,
    /// Running byte footprint of cached strings in `last_snapshot_by_path`.
    last_snapshot_bytes: usize,
}

impl TerminalTimelineState {
    fn snapshot_len(snap: &Option<String>) -> usize {
        snap.as_ref().map_or(0, String::len)
    }

    fn record_last_snapshot(&mut self, rel_path: String, snapshot: Option<String>) {
        let new_len = Self::snapshot_len(&snapshot);
        if let Some(prev) = self
            .last_snapshot_by_path
            .insert(rel_path.clone(), snapshot)
        {
            self.last_snapshot_bytes = self
                .last_snapshot_bytes
                .saturating_sub(Self::snapshot_len(&prev));
            if let Some(pos) = self.last_snapshot_order.iter().position(|p| p == &rel_path) {
                self.last_snapshot_order.remove(pos);
            }
        }
        self.last_snapshot_bytes = self.last_snapshot_bytes.saturating_add(new_len);
        self.last_snapshot_order.push_back(rel_path);

        while self.last_snapshot_by_path.len() > MAX_LAST_SNAPSHOT_ENTRIES
            || (self.last_snapshot_bytes > MAX_LAST_SNAPSHOT_TOTAL_BYTES
                && self.last_snapshot_by_path.len() > 1)
        {
            let Some(oldest) = self.last_snapshot_order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.last_snapshot_by_path.remove(&oldest) {
                self.last_snapshot_bytes = self
                    .last_snapshot_bytes
                    .saturating_sub(Self::snapshot_len(&evicted));
            }
        }
    }

    fn remove_last_snapshot(&mut self, rel_path: &str) {
        if let Some(removed) = self.last_snapshot_by_path.remove(rel_path) {
            self.last_snapshot_bytes = self
                .last_snapshot_bytes
                .saturating_sub(Self::snapshot_len(&removed));
            if let Some(pos) = self.last_snapshot_order.iter().position(|p| p == rel_path) {
                self.last_snapshot_order.remove(pos);
            }
        }
    }

    fn clear_last_snapshots(&mut self) {
        self.last_snapshot_by_path.clear();
        self.last_snapshot_order.clear();
        self.last_snapshot_bytes = 0;
        self.last_tool_at.clear();
    }

    fn push_event(&mut self, mut ev: TimelineEvent) -> u64 {
        self.next_seq += 1;
        ev.seq = self.next_seq;
        if ev.state_id.is_none() {
            ev.state_id = Some(compute_event_state_id(&ev));
        }
        let seq = ev.seq;
        if self.events.len() >= MAX_TIMELINE_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(ev);
        seq
    }
}

/// Deterministic SHA-256 hex digest for fail-closed review revert guards.
pub fn content_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn compute_event_state_id(ev: &TimelineEvent) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ev.terminal_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(ev.seq.to_le_bytes());
    hasher.update(b"\0");
    match &ev.kind {
        TimelineEventKind::AgentStart { run_id } => {
            hasher.update(b"start:");
            if let Some(id) = run_id {
                hasher.update(id.as_bytes());
            }
        }
        TimelineEventKind::AgentSettled { outcome } => {
            hasher.update(b"settled:");
            if let Some(o) = outcome {
                hasher.update(o.as_bytes());
            }
        }
        TimelineEventKind::Tool { name, rel_path, ok } => {
            hasher.update(b"tool:");
            hasher.update(name.as_bytes());
            hasher.update(if *ok {
                ":ok:".as_bytes()
            } else {
                ":err:".as_bytes()
            });
            if let Some(p) = rel_path {
                hasher.update(p.as_bytes());
            }
        }
        TimelineEventKind::DiskChange { rel_path } => {
            hasher.update(b"disk:");
            hasher.update(rel_path.as_bytes());
        }
    }
    hasher.update(b"\0");
    if let Some(snap) = &ev.snapshot_content {
        hasher.update(snap.as_bytes());
    }
    if let Some(label) = ev.source_label.as_deref() {
        hasher.update(b"\0src:");
        hasher.update(label.as_bytes());
    }
    let digest = hasher.finalize();
    let mut out = String::with_capacity(16);
    for b in &digest[..8] {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

/// Clamped timeline navigation matching `v0.1.80:stepTimelineIndex`.
pub fn step_timeline_index(count: usize, index: usize, delta: isize) -> Option<usize> {
    if count == 0 || index >= count {
        return None;
    }
    let next = index as isize + delta;
    if next < 0 || next >= count as isize {
        None
    } else {
        Some(next as usize)
    }
}

fn disk_sha256_or_empty(path: &Path) -> String {
    match fs::read(path) {
        Ok(bytes) => content_sha256_hex(&bytes),
        Err(_) => content_sha256_hex(b""),
    }
}

fn baseline_matches_snapshot(baseline: &BaselineState, snapshot: &Option<String>) -> bool {
    match (baseline, snapshot) {
        (BaselineState::Created, None) => true,
        (BaselineState::Existing(b), Some(s)) => b == s,
        _ => false,
    }
}

fn classify_review_status(baseline: &BaselineState, current: &Option<String>) -> ReviewFileStatus {
    match (baseline, current) {
        (BaselineState::Created, Some(_)) => ReviewFileStatus::Created,
        (BaselineState::Existing(_), None) => ReviewFileStatus::Deleted,
        _ => ReviewFileStatus::Modified,
    }
}

fn update_modified_entry(
    rv: &mut ReviewScopeState,
    rel_path: &str,
    baseline: BaselineState,
    snapshot: Option<String>,
    now: u64,
) {
    let status = classify_review_status(&baseline, &snapshot);
    if baseline_matches_snapshot(&baseline, &snapshot) {
        rv.modified.remove(rel_path);
        rv.git_backed_paths.remove(rel_path);
    } else {
        rv.accepted_hashes.remove(rel_path);
        rv.modified.insert(
            rel_path.to_string(),
            ReviewedFile {
                rel_path: rel_path.to_string(),
                status,
                baseline: baseline.to_option(),
                last_modified_ms: now,
            },
        );
    }
}

#[derive(Default)]
pub struct TimelineReviewStore {
    by_terminal: BTreeMap<String, TerminalTimelineState>,
    review_scopes: BTreeMap<ReviewScope, ReviewScopeState>,
    terminal_scopes: BTreeMap<String, ReviewScope>,
}

impl TimelineReviewStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn bind_terminal_scope(&mut self, terminal_id: &str, scope: ReviewScope) {
        self.terminal_scopes
            .insert(terminal_id.to_string(), scope.clone());
        let legacy = ReviewScope::Terminal(terminal_id.to_string());
        if scope != legacy
            && let Some(old) = self.review_scopes.remove(&legacy)
        {
            let target = self.review_scopes.entry(scope).or_default();
            for (rel, base) in old.baselines {
                match target.baselines.get(&rel) {
                    Some(existing) if existing.is_known() => {}
                    Some(_) if !base.is_known() => {}
                    _ => {
                        target.baselines.insert(rel, base);
                    }
                }
            }
            for (rel, mut file) in old.modified {
                let earliest = match target.baselines.get(&rel) {
                    Some(existing) if existing.is_known() => existing.clone(),
                    _ => {
                        let candidate = BaselineState::from_option(file.baseline.clone());
                        target.baselines.insert(rel.clone(), candidate.clone());
                        candidate
                    }
                };
                file.baseline = earliest.to_option();
                target
                    .modified
                    .entry(rel)
                    .and_modify(|existing| {
                        if file.last_modified_ms > existing.last_modified_ms {
                            existing.last_modified_ms = file.last_modified_ms;
                            existing.status = file.status;
                        }
                    })
                    .or_insert(file);
            }
            for (rel, sha) in old.accepted_hashes {
                target.accepted_hashes.entry(rel).or_insert(sha);
            }
            for rel in old.git_backed_paths {
                target.git_backed_paths.insert(rel);
            }
        }
    }

    pub fn has_bound_scope(&self, terminal_id: &str) -> bool {
        self.terminal_scopes.contains_key(terminal_id)
    }

    pub fn scope_for_terminal(&self, terminal_id: &str) -> ReviewScope {
        self.terminal_scopes
            .get(terminal_id)
            .cloned()
            .unwrap_or_else(|| ReviewScope::Terminal(terminal_id.to_string()))
    }

    pub fn remove_terminal(&mut self, terminal_id: &str) {
        self.by_terminal.remove(terminal_id);
        let prev = self.terminal_scopes.remove(terminal_id);
        if prev.is_none() || matches!(prev, Some(ReviewScope::Terminal(_))) {
            self.review_scopes
                .remove(&ReviewScope::Terminal(terminal_id.to_string()));
        }
    }

    fn clear_last_snapshot_for_scope(&mut self, scope: &ReviewScope, rel_path: Option<&str>) {
        for (tid, st) in &mut self.by_terminal {
            let matches_scope = match self.terminal_scopes.get(tid) {
                Some(bound) => bound == scope,
                None => matches!(scope, ReviewScope::Terminal(id) if id == tid),
            };
            if matches_scope {
                match rel_path {
                    Some(rel) => st.remove_last_snapshot(rel),
                    None => st.clear_last_snapshots(),
                }
            }
        }
    }

    pub fn events_for(&self, terminal_id: &str) -> Vec<&TimelineEvent> {
        self.by_terminal
            .get(terminal_id)
            .map(|st| st.events.iter().collect())
            .unwrap_or_default()
    }

    pub fn event_by_seq(&self, terminal_id: &str, seq: u64) -> Option<&TimelineEvent> {
        self.by_terminal
            .get(terminal_id)
            .and_then(|st| st.events.iter().find(|e| e.seq == seq))
    }

    pub fn modified_files_for_scope(&self, scope: &ReviewScope) -> Vec<&ReviewedFile> {
        self.review_scopes
            .get(scope)
            .map(|rv| rv.modified.values().collect())
            .unwrap_or_default()
    }

    pub fn modified_files(&self, terminal_id: &str) -> Vec<&ReviewedFile> {
        self.modified_files_for_scope(&self.scope_for_terminal(terminal_id))
    }

    pub fn modified_count_for_scope(&self, scope: &ReviewScope) -> usize {
        self.review_scopes
            .get(scope)
            .map(|rv| rv.modified.len())
            .unwrap_or(0)
    }

    pub fn modified_count(&self, terminal_id: &str) -> usize {
        self.modified_count_for_scope(&self.scope_for_terminal(terminal_id))
    }

    pub fn reviewed_file_for_scope(
        &self,
        scope: &ReviewScope,
        rel_path: &str,
    ) -> Option<&ReviewedFile> {
        self.review_scopes
            .get(scope)
            .and_then(|rv| rv.modified.get(rel_path))
    }

    pub fn reviewed_file(&self, terminal_id: &str, rel_path: &str) -> Option<&ReviewedFile> {
        self.reviewed_file_for_scope(&self.scope_for_terminal(terminal_id), rel_path)
    }

    /// Capture the pre-edit baseline for `rel_path` in `scope` if not already anchored.
    pub fn capture_baseline_for_scope(
        &mut self,
        scope: &ReviewScope,
        project_root: &Path,
        rel_path: &str,
    ) {
        let Some(norm) = normalize_project_rel(project_root, rel_path) else {
            return;
        };
        let rv = self.review_scopes.entry(scope.clone()).or_default();
        if rv.baselines.get(&norm).is_some_and(BaselineState::is_known) {
            return;
        }
        let baseline = capture_disk_baseline(&project_root.join(&norm));
        rv.baselines.insert(norm, baseline);
    }

    /// Capture the pre-edit baseline for `rel_path` if not already anchored for this terminal's scope.
    pub fn capture_baseline_if_missing(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) {
        let scope = self.scope_for_terminal(terminal_id);
        self.capture_baseline_for_scope(&scope, project_root, rel_path);
    }

    /// Reconcile a Git working-tree snapshot into `scope`.
    ///
    /// Keeps `Accept` / `Accept Hunk` decisions sticky until the file changes again or
    /// is committed, and automatically clears files that are no longer dirty in Git.
    pub fn reconcile_git_snapshot(
        &mut self,
        scope: &ReviewScope,
        project_root: &Path,
        snapshot: &GitReviewSnapshot,
    ) -> bool {
        if !snapshot.is_repo {
            return false;
        }
        let now = now_ms();
        let rv = self.review_scopes.entry(scope.clone()).or_default();
        let prev_len = rv.modified.len();
        let mut changed = false;
        let mut dirty_paths: BTreeSet<String> = BTreeSet::new();

        for entry in &snapshot.changes {
            if validate_rel_path(&entry.rel_path).is_err() {
                continue;
            }
            dirty_paths.insert(entry.rel_path.clone());
            let (disk_sha, disk_text) = if let Some(precomputed_sha) = &entry.disk_sha256 {
                if rv
                    .accepted_hashes
                    .get(&entry.rel_path)
                    .is_some_and(|accepted| accepted == precomputed_sha)
                {
                    if rv.modified.remove(&entry.rel_path).is_some() {
                        changed = true;
                    }
                    continue;
                }
                (precomputed_sha.clone(), entry.disk_text.clone())
            } else {
                let full = project_root.join(&entry.rel_path);
                let bytes = fs::read(&full).ok();
                let sha = content_sha256_hex(bytes.as_deref().unwrap_or(b""));
                if rv
                    .accepted_hashes
                    .get(&entry.rel_path)
                    .is_some_and(|accepted| accepted == &sha)
                {
                    if rv.modified.remove(&entry.rel_path).is_some() {
                        changed = true;
                    }
                    continue;
                }
                let text = match bytes {
                    Some(b) => match String::from_utf8(b) {
                        Ok(s) => Some(s),
                        Err(_) => continue,
                    },
                    None => None,
                };
                (sha, text)
            };
            let _ = disk_sha;
            rv.accepted_hashes.remove(&entry.rel_path);
            let git_baseline = BaselineState::from_option(entry.head_text.clone());
            let baseline = match rv.baselines.get(&entry.rel_path) {
                Some(existing) if existing.is_known() => existing.clone(),
                _ => {
                    rv.baselines
                        .insert(entry.rel_path.clone(), git_baseline.clone());
                    git_baseline
                }
            };
            if baseline_matches_snapshot(&baseline, &disk_text) {
                if rv.modified.remove(&entry.rel_path).is_some() {
                    changed = true;
                }
                rv.git_backed_paths.remove(&entry.rel_path);
                continue;
            }
            let status = classify_review_status(&baseline, &disk_text);
            let baseline_opt = baseline.to_option();
            let preserve_existing = rv
                .modified
                .get(&entry.rel_path)
                .is_some_and(|cur| cur.status == status && cur.baseline == baseline_opt);
            if !preserve_existing {
                rv.modified.insert(
                    entry.rel_path.clone(),
                    ReviewedFile {
                        rel_path: entry.rel_path.clone(),
                        status,
                        baseline: baseline_opt,
                        last_modified_ms: now,
                    },
                );
                changed = true;
            }
            rv.git_backed_paths.insert(entry.rel_path.clone());
        }

        rv.accepted_hashes
            .retain(|k, _| dirty_paths.contains(k.as_str()));
        let cleared_git: Vec<String> = rv
            .git_backed_paths
            .iter()
            .filter(|k| !dirty_paths.contains(k.as_str()))
            .cloned()
            .collect();
        for rel in cleared_git {
            rv.git_backed_paths.remove(&rel);
            rv.baselines.remove(&rel);
            if rv.modified.remove(&rel).is_some() {
                changed = true;
            }
        }
        changed || rv.modified.len() != prev_len
    }

    /// Record a structured sidecar event from an agent terminal.
    pub fn record_sidecar_event(&mut self, project_root: Option<&Path>, event: &SidecarEvent) {
        let now = now_ms();
        let scope = self.scope_for_terminal(&event.terminal_id);
        match &event.kind {
            SidecarEventKind::AgentStart { run_id } => {
                let st = self
                    .by_terminal
                    .entry(event.terminal_id.clone())
                    .or_default();
                st.in_flight_mutating.clear();
                st.push_event(TimelineEvent {
                    seq: 0,
                    timestamp_ms: now,
                    terminal_id: event.terminal_id.clone(),
                    kind: TimelineEventKind::AgentStart {
                        run_id: run_id.clone(),
                    },
                    snapshot_content: None,
                    state_id: None,
                    source_label: None,
                });
            }
            SidecarEventKind::ToolStart { name, path } => {
                if is_mutating_tool(name)
                    && let (Some(root), Some(raw_path)) = (project_root, path.as_deref())
                {
                    self.capture_baseline_for_scope(&scope, root, raw_path);
                    if let Some(norm) = normalize_project_rel(root, raw_path) {
                        let st = self
                            .by_terminal
                            .entry(event.terminal_id.clone())
                            .or_default();
                        *st.in_flight_mutating.entry(norm).or_insert(0) += 1;
                    }
                }
            }
            SidecarEventKind::ToolEnd { name, ok, path } => {
                if !is_mutating_tool(name) {
                    return;
                }
                let rel_path = path
                    .as_deref()
                    .and_then(|p| project_root.and_then(|r| normalize_project_rel(r, p)));
                let snapshot = match (project_root, rel_path.as_deref()) {
                    (Some(root), Some(rel)) => read_bounded_utf8(&root.join(rel)),
                    _ => None,
                };
                let st = self
                    .by_terminal
                    .entry(event.terminal_id.clone())
                    .or_default();
                if let Some(rel) = rel_path.as_deref()
                    && let Some(count) = st.in_flight_mutating.get_mut(rel)
                {
                    if *count <= 1 {
                        st.in_flight_mutating.remove(rel);
                    } else {
                        *count -= 1;
                    }
                }
                let rv_baseline = rel_path.as_deref().and_then(|rel| {
                    self.review_scopes
                        .get(&scope)
                        .and_then(|rv| rv.baselines.get(rel))
                        .and_then(|b| match b {
                            BaselineState::Created => Some(None),
                            BaselineState::Existing(s) => Some(Some(s.clone())),
                            BaselineState::Unknown => None,
                        })
                });
                let prev_snapshot = rel_path
                    .as_deref()
                    .and_then(|rel| st.last_snapshot_by_path.get(rel).cloned().or(rv_baseline));
                if let Some(rel) = rel_path.as_deref() {
                    st.last_tool_at.insert(rel.to_string(), now);
                    st.record_last_snapshot(rel.to_string(), snapshot.clone());
                }
                if *ok && let Some(rel) = rel_path.as_deref() {
                    let rv = self.review_scopes.entry(scope).or_default();
                    let baseline = rv
                        .baselines
                        .entry(rel.to_string())
                        .or_insert(BaselineState::Unknown)
                        .clone();
                    update_modified_entry(rv, rel, baseline, snapshot.clone(), now);
                }
                // Suppress noise dots when disk content did not change on a tracked project.
                if project_root.is_some() {
                    if !*ok && (rel_path.is_none() || prev_snapshot.as_ref() == Some(&snapshot)) {
                        return;
                    }
                    if *ok && rel_path.is_some() && prev_snapshot.as_ref() == Some(&snapshot) {
                        return;
                    }
                }
                // Fold watcher-before-ToolEnd duplicates or consecutive edits to the same file.
                if let Some(rel) = rel_path.as_deref()
                    && let Some(last) = st.events.back_mut()
                {
                    let watcher_dup = matches!(
                        &last.kind,
                        TimelineEventKind::DiskChange { rel_path: p } if p == rel
                    ) && (last.snapshot_content == snapshot
                        || now.saturating_sub(last.timestamp_ms) < TOOL_CHANGE_DEDUP_MS);
                    let same_file_tool = *ok
                        && matches!(
                            &last.kind,
                            TimelineEventKind::Tool { rel_path: Some(p), ok: true, .. } if p == rel
                        );
                    if watcher_dup || same_file_tool {
                        last.timestamp_ms = now;
                        last.kind = TimelineEventKind::Tool {
                            name: name.clone(),
                            rel_path: Some(rel.to_string()),
                            ok: *ok,
                        };
                        last.snapshot_content = snapshot;
                        last.state_id = Some(compute_event_state_id(last));
                        return;
                    }
                }
                st.push_event(TimelineEvent {
                    seq: 0,
                    timestamp_ms: now,
                    terminal_id: event.terminal_id.clone(),
                    kind: TimelineEventKind::Tool {
                        name: name.clone(),
                        rel_path,
                        ok: *ok,
                    },
                    snapshot_content: snapshot,
                    state_id: None,
                    source_label: None,
                });
            }
            SidecarEventKind::AgentSettled { outcome, .. } => {
                let st = self
                    .by_terminal
                    .entry(event.terminal_id.clone())
                    .or_default();
                st.in_flight_mutating.clear();
                if let Some(last) = st.events.back_mut()
                    && matches!(last.kind, TimelineEventKind::AgentStart { .. })
                {
                    last.timestamp_ms = now;
                    last.kind = TimelineEventKind::AgentSettled {
                        outcome: outcome.clone(),
                    };
                    last.state_id = Some(compute_event_state_id(last));
                    return;
                }
                st.push_event(TimelineEvent {
                    seq: 0,
                    timestamp_ms: now,
                    terminal_id: event.terminal_id.clone(),
                    kind: TimelineEventKind::AgentSettled {
                        outcome: outcome.clone(),
                    },
                    snapshot_content: None,
                    state_id: None,
                    source_label: None,
                });
            }
            _ => {}
        }
    }

    /// Record a file change performed by a delegated child sub-session or background subagent
    /// onto a parent terminal's timeline strip, upgrading any unattributed watcher dot in place.
    pub fn record_delegated_file_change(
        &mut self,
        parent_terminal_id: &str,
        source_label: &str,
        project_root: &Path,
        tool_name: &str,
        raw_path: &str,
        ok: bool,
    ) -> bool {
        if !is_mutating_tool(tool_name) {
            return false;
        }
        let Some(rel_path) = normalize_project_rel(project_root, raw_path) else {
            return false;
        };
        let clean_label = source_label.trim();
        let clean_label = if clean_label.is_empty() {
            "sub-session"
        } else {
            clean_label
        };
        let now = now_ms();
        let snapshot = read_bounded_utf8(&project_root.join(&rel_path));
        let scope = self.scope_for_terminal(parent_terminal_id);
        if ok {
            let rv = self.review_scopes.entry(scope.clone()).or_default();
            let baseline = rv
                .baselines
                .entry(rel_path.clone())
                .or_insert(BaselineState::Unknown)
                .clone();
            update_modified_entry(rv, &rel_path, baseline, snapshot.clone(), now);
        }
        let st = self
            .by_terminal
            .entry(parent_terminal_id.to_string())
            .or_default();
        let rv_baseline = self
            .review_scopes
            .get(&scope)
            .and_then(|rv| rv.baselines.get(&rel_path))
            .and_then(|b| match b {
                BaselineState::Created => Some(None),
                BaselineState::Existing(s) => Some(Some(s.clone())),
                BaselineState::Unknown => None,
            });
        let prev_snapshot = st
            .last_snapshot_by_path
            .get(&rel_path)
            .cloned()
            .or(rv_baseline);
        let watcher_dup = st.events.back().is_some_and(|last| {
            last.source_label.is_none()
                && matches!(
                    &last.kind,
                    TimelineEventKind::DiskChange { rel_path: p } if p == &rel_path
                )
                && (last.snapshot_content == snapshot
                    || now.saturating_sub(last.timestamp_ms) < TOOL_CHANGE_DEDUP_MS)
        });
        st.last_tool_at.insert(rel_path.clone(), now);
        st.record_last_snapshot(rel_path.clone(), snapshot.clone());
        if watcher_dup && let Some(last) = st.events.back_mut() {
            last.timestamp_ms = now;
            last.kind = TimelineEventKind::Tool {
                name: tool_name.to_string(),
                rel_path: Some(rel_path),
                ok,
            };
            last.snapshot_content = snapshot;
            last.source_label = Some(clean_label.to_string());
            last.state_id = Some(compute_event_state_id(last));
            return true;
        }
        if prev_snapshot.as_ref() == Some(&snapshot) {
            return false;
        }
        if ok
            && let Some(last) = st.events.back_mut()
            && last.source_label.as_deref() == Some(clean_label)
            && matches!(
                &last.kind,
                TimelineEventKind::Tool { rel_path: Some(p), ok: true, .. } if p == &rel_path
            )
        {
            last.timestamp_ms = now;
            last.kind = TimelineEventKind::Tool {
                name: tool_name.to_string(),
                rel_path: Some(rel_path),
                ok,
            };
            last.snapshot_content = snapshot;
            last.state_id = Some(compute_event_state_id(last));
            return true;
        }
        st.push_event(TimelineEvent {
            seq: 0,
            timestamp_ms: now,
            terminal_id: parent_terminal_id.to_string(),
            kind: TimelineEventKind::Tool {
                name: tool_name.to_string(),
                rel_path: Some(rel_path),
                ok,
            },
            snapshot_content: snapshot,
            state_id: None,
            source_label: Some(clean_label.to_string()),
        });
        true
    }

    /// Record a filesystem watcher change while an agent run is active.
    pub fn record_disk_change(&mut self, terminal_id: &str, project_root: &Path, rel_path: &str) {
        let Some(norm) = normalize_project_rel(project_root, rel_path) else {
            return;
        };
        let full = project_root.join(&norm);
        if full.is_dir() {
            return;
        }
        let snapshot = read_bounded_utf8(&full);
        let now = now_ms();
        let scope = self.scope_for_terminal(terminal_id);
        let existing_baseline = if let Some(rv) = self.review_scopes.get_mut(&scope)
            && let Some(existing) = rv.baselines.get(&norm).cloned()
        {
            update_modified_entry(rv, &norm, existing.clone(), snapshot.clone(), now);
            Some(existing)
        } else {
            None
        };
        let st = self.by_terminal.entry(terminal_id.to_string()).or_default();
        // Defer watcher updates while a mutating tool is in flight on this path;
        // `ToolEnd` will record the authoritative timeline dot.
        if st.in_flight_mutating.get(&norm).copied().unwrap_or(0) > 0 {
            return;
        }
        // Ignore duplicate/no-op watcher echoes (e.g. FSEvents firing after a tool edit with
        // identical content, or metadata-only notifications).
        if st.last_snapshot_by_path.get(&norm) == Some(&snapshot) {
            return;
        }
        let was_tracked_text = matches!(existing_baseline, Some(BaselineState::Existing(_)))
            || matches!(st.last_snapshot_by_path.get(&norm), Some(Some(_)));
        if snapshot.is_none() && !was_tracked_text {
            st.record_last_snapshot(norm, None);
            return;
        }
        // Attribute watcher arrival to a recent mutating tool call when its snapshot was pending.
        if st
            .last_tool_at
            .get(&norm)
            .is_some_and(|&at| now.saturating_sub(at) < TOOL_CHANGE_DEDUP_MS)
            && let Some(last) = st.events.back_mut()
            && matches!(
                &last.kind,
                TimelineEventKind::Tool {
                    rel_path: Some(p),
                    ..
                } if p == &norm
            )
            && last.snapshot_content.is_none()
        {
            last.snapshot_content = snapshot.clone();
            last.state_id = Some(compute_event_state_id(last));
            st.record_last_snapshot(norm, snapshot);
            return;
        }
        st.record_last_snapshot(norm.clone(), snapshot.clone());
        // Burst coalescing (`v0.1.80:CHANGE_BURST_MS`): a build or install writing many files
        // refreshes the latest disk-change dot instead of spraying hundreds of timeline items.
        if let Some(last) = st.events.back_mut()
            && (matches!(last.kind, TimelineEventKind::DiskChange { .. })
                && now.saturating_sub(last.timestamp_ms) < CHANGE_BURST_MS
                || matches!(&last.kind, TimelineEventKind::DiskChange { rel_path: prev } if prev == &norm))
        {
            last.timestamp_ms = now;
            last.kind = TimelineEventKind::DiskChange { rel_path: norm };
            last.snapshot_content = snapshot;
            last.state_id = Some(compute_event_state_id(last));
            return;
        }
        st.push_event(TimelineEvent {
            seq: 0,
            timestamp_ms: now,
            terminal_id: terminal_id.to_string(),
            kind: TimelineEventKind::DiskChange { rel_path: norm },
            snapshot_content: snapshot,
            state_id: None,
            source_label: None,
        });
    }

    /// Compute current per-hunk diff for a reviewed file in `scope` against disk content.
    pub fn hunks_for_scope(
        &self,
        scope: &ReviewScope,
        project_root: &Path,
        rel_path: &str,
    ) -> Result<(String, String, Vec<ReviewHunkView>), String> {
        let reviewed = self
            .reviewed_file_for_scope(scope, rel_path)
            .ok_or_else(|| format!("no review state for {rel_path}"))?;
        let baseline = reviewed.baseline.clone().unwrap_or_default();
        let full = project_root.join(validate_rel_path(rel_path).map_err(|e| e.to_string())?);
        let current = read_bounded_utf8(&full).unwrap_or_default();
        let hunks = compute_review_hunks(&baseline, &current);
        Ok((baseline, current, hunks))
    }

    /// Compute current per-hunk diff for a reviewed file against disk content.
    pub fn hunks_for_file(
        &self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) -> Result<(String, String, Vec<ReviewHunkView>), String> {
        self.hunks_for_scope(
            &self.scope_for_terminal(terminal_id),
            project_root,
            rel_path,
        )
    }

    /// Fold one hunk into the stored baseline for `scope`.
    pub fn accept_hunk_in_scope(
        &mut self,
        scope: &ReviewScope,
        rel_path: &str,
        disk_text: &str,
        hunk: &ReviewHunkSpec,
    ) -> Result<HunkAcceptOutcome, String> {
        let rv = self
            .review_scopes
            .get_mut(scope)
            .ok_or_else(|| "no review state for scope".to_string())?;
        let current_baseline = match rv.baselines.get(rel_path) {
            Some(BaselineState::Existing(s)) => s.as_str(),
            _ => "",
        };
        let next_baseline =
            apply_hunk_replacement(current_baseline, disk_text, hunk, HunkDirection::Accept)?;
        rv.baselines.insert(
            rel_path.to_string(),
            BaselineState::Existing(next_baseline.clone()),
        );
        if next_baseline == disk_text {
            rv.modified.remove(rel_path);
            rv.accepted_hashes.insert(
                rel_path.to_string(),
                content_sha256_hex(disk_text.as_bytes()),
            );
            return Ok(HunkAcceptOutcome {
                baseline: next_baseline,
                fully_accepted: true,
            });
        }
        rv.accepted_hashes.remove(rel_path);
        if let Some(entry) = rv.modified.get_mut(rel_path) {
            entry.baseline = Some(next_baseline.clone());
            entry.status = ReviewFileStatus::Modified;
        }
        Ok(HunkAcceptOutcome {
            baseline: next_baseline,
            fully_accepted: false,
        })
    }

    /// Fold one hunk into the stored baseline (`v0.1.80:acceptReviewHunkOnInstance`).
    pub fn accept_hunk(
        &mut self,
        terminal_id: &str,
        rel_path: &str,
        disk_text: &str,
        hunk: &ReviewHunkSpec,
    ) -> Result<HunkAcceptOutcome, String> {
        let scope = self.scope_for_terminal(terminal_id);
        self.accept_hunk_in_scope(&scope, rel_path, disk_text, hunk)
    }

    /// Restore one hunk on disk from the stored baseline for `scope`.
    pub fn revert_hunk_in_scope(
        &mut self,
        scope: &ReviewScope,
        project_root: &Path,
        rel_path: &str,
        disk_text: &str,
        hunk: &ReviewHunkSpec,
    ) -> Result<HunkRevertOutcome, String> {
        let validated = validate_rel_path(rel_path).map_err(|e| e.to_string())?;
        reject_symlinks_under_root(project_root, &validated)?;
        let full = project_root.join(&validated);
        let rv = self
            .review_scopes
            .get_mut(scope)
            .ok_or_else(|| "no review state for scope".to_string())?;
        let (was_created, baseline) = match rv
            .baselines
            .get(rel_path)
            .ok_or_else(|| "no baseline captured for this file".to_string())?
        {
            BaselineState::Created => (true, ""),
            BaselineState::Existing(text) => (false, text.as_str()),
            BaselineState::Unknown => {
                return Err(format!(
                    "cannot revert hunk in {rel_path}: pre-edit baseline is unknown"
                ));
            }
        };
        let next_disk = apply_hunk_replacement(baseline, disk_text, hunk, HunkDirection::Revert)?;
        rv.accepted_hashes.remove(rel_path);
        if was_created && next_disk.is_empty() {
            if full.exists() {
                std::fs::remove_file(&full).map_err(|e| e.to_string())?;
            }
            rv.baselines.remove(rel_path);
            rv.modified.remove(rel_path);
            rv.git_backed_paths.remove(rel_path);
            self.clear_last_snapshot_for_scope(scope, Some(rel_path));
            return Ok(HunkRevertOutcome {
                next_disk,
                fully_reverted: true,
            });
        }
        durable_atomic_write(&full, next_disk.as_bytes()).map_err(|e| e.to_string())?;
        if next_disk == baseline {
            rv.baselines.remove(rel_path);
            rv.modified.remove(rel_path);
            rv.git_backed_paths.remove(rel_path);
            self.clear_last_snapshot_for_scope(scope, Some(rel_path));
            return Ok(HunkRevertOutcome {
                next_disk,
                fully_reverted: true,
            });
        }
        Ok(HunkRevertOutcome {
            next_disk,
            fully_reverted: false,
        })
    }

    /// Restore one hunk on disk from the stored baseline (`v0.1.80:revertReviewHunkOnInstance`).
    pub fn revert_hunk(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
        disk_text: &str,
        hunk: &ReviewHunkSpec,
    ) -> Result<HunkRevertOutcome, String> {
        let scope = self.scope_for_terminal(terminal_id);
        self.revert_hunk_in_scope(&scope, project_root, rel_path, disk_text, hunk)
    }

    fn in_flight_paths_for_scope(&self, scope: &ReviewScope) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for (tid, st) in &self.by_terminal {
            if self.scope_for_terminal(tid) == *scope {
                for (rel, count) in &st.in_flight_mutating {
                    if *count > 0 {
                        out.insert(rel.clone());
                    }
                }
            }
        }
        out
    }

    /// Accept all current changes in `rel_path` inside `scope`.
    pub fn accept_file_in_scope(
        &mut self,
        scope: &ReviewScope,
        project_root: Option<&Path>,
        rel_path: &str,
    ) {
        let in_flight = self.in_flight_paths_for_scope(scope);
        if let Some(rv) = self.review_scopes.get_mut(scope) {
            if let Some(root) = project_root {
                rv.accepted_hashes.insert(
                    rel_path.to_string(),
                    disk_sha256_or_empty(&root.join(rel_path)),
                );
                if in_flight.contains(rel_path) {
                    rv.baselines.insert(
                        rel_path.to_string(),
                        capture_disk_baseline(&root.join(rel_path)),
                    );
                } else {
                    rv.baselines.remove(rel_path);
                }
            } else if !in_flight.contains(rel_path) {
                rv.baselines.remove(rel_path);
            }
            rv.modified.remove(rel_path);
        }
        self.clear_last_snapshot_for_scope(scope, Some(rel_path));
    }

    /// Accept all current changes in `rel_path` and remove it from pending review.
    pub fn accept_file(&mut self, terminal_id: &str, rel_path: &str) {
        let scope = self.scope_for_terminal(terminal_id);
        self.accept_file_in_scope(&scope, None, rel_path);
    }

    /// Accept/clear all pending modified files in `scope`. Returns cleared count.
    pub fn accept_all_in_scope(
        &mut self,
        scope: &ReviewScope,
        project_root: Option<&Path>,
    ) -> usize {
        let in_flight = self.in_flight_paths_for_scope(scope);
        let count = if let Some(rv) = self.review_scopes.get_mut(scope) {
            let count = rv.modified.len();
            if let Some(root) = project_root {
                let paths: Vec<String> = rv.modified.keys().cloned().collect();
                for rel in paths {
                    let sha = disk_sha256_or_empty(&root.join(&rel));
                    rv.accepted_hashes.insert(rel, sha);
                }
                rv.baselines.retain(|k, _| in_flight.contains(k.as_str()));
                for rel in &in_flight {
                    rv.baselines
                        .insert(rel.clone(), capture_disk_baseline(&root.join(rel)));
                }
            } else {
                rv.baselines.retain(|k, _| in_flight.contains(k.as_str()));
            }
            rv.modified.clear();
            count
        } else {
            0
        };
        self.clear_last_snapshot_for_scope(scope, None);
        count
    }

    /// Accept/clear all pending modified files for `terminal_id`. Returns cleared count.
    pub fn accept_all_files(&mut self, terminal_id: &str) -> usize {
        let scope = self.scope_for_terminal(terminal_id);
        self.accept_all_in_scope(&scope, None)
    }

    /// Restore review tracking after undoing a whole-file revert in `scope`.
    pub fn restore_reverted_file_in_scope(
        &mut self,
        scope: &ReviewScope,
        rel_path: &str,
        baseline: Option<String>,
        restored_content: &str,
    ) {
        let rv = self.review_scopes.entry(scope.clone()).or_default();
        rv.accepted_hashes.remove(rel_path);
        if baseline.as_deref() == Some(restored_content) {
            rv.baselines.remove(rel_path);
            rv.modified.remove(rel_path);
            rv.git_backed_paths.remove(rel_path);
            return;
        }
        let state = BaselineState::from_option(baseline.clone());
        let status = classify_review_status(&state, &Some(restored_content.to_string()));
        rv.baselines.insert(rel_path.to_string(), state);
        rv.modified.insert(
            rel_path.to_string(),
            ReviewedFile {
                rel_path: rel_path.to_string(),
                status,
                baseline,
                last_modified_ms: now_ms(),
            },
        );
    }

    /// Restore review tracking after undoing a whole-file revert.
    pub fn restore_reverted_file(
        &mut self,
        terminal_id: &str,
        rel_path: &str,
        baseline: Option<String>,
        restored_content: &str,
    ) {
        let scope = self.scope_for_terminal(terminal_id);
        self.restore_reverted_file_in_scope(&scope, rel_path, baseline, restored_content);
    }

    /// Restore a timeline moment's captured file snapshot back to disk atomically.
    pub fn restore_event_snapshot(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        seq: u64,
    ) -> Result<(String, String), String> {
        let ev = self
            .event_by_seq(terminal_id, seq)
            .cloned()
            .ok_or_else(|| format!("Timeline event #{seq} not found"))?;
        let rel_path = match &ev.kind {
            TimelineEventKind::Tool { rel_path, .. } => rel_path.clone(),
            TimelineEventKind::DiskChange { rel_path } => Some(rel_path.clone()),
            _ => None,
        }
        .ok_or_else(|| format!("Timeline #{seq} has no file path to restore"))?;
        let content = ev
            .snapshot_content
            .ok_or_else(|| format!("Timeline #{seq} has no file snapshot to restore"))?;
        let validated = validate_rel_path(&rel_path).map_err(|e| e.to_string())?;
        reject_symlinks_under_root(project_root, &validated)?;
        self.capture_baseline_if_missing(terminal_id, project_root, &rel_path);
        let full = project_root.join(&validated);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        durable_atomic_write(&full, content.as_bytes()).map_err(|e| e.to_string())?;
        self.record_disk_change(terminal_id, project_root, &rel_path);
        Ok((rel_path, content))
    }

    /// Revert an entire reviewed file back to its pre-run baseline (or remove it if newly created).
    pub fn revert_file(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) -> Result<FileRevertOutcome, String> {
        self.revert_file_checked(terminal_id, project_root, rel_path, None)
    }

    /// Fail-closed file revert verifying no symlinks, inode stability, and expected disk digest.
    pub fn revert_file_checked_in_scope(
        &mut self,
        scope: &ReviewScope,
        project_root: &Path,
        rel_path: &str,
        expected_disk_sha: Option<&str>,
    ) -> Result<FileRevertOutcome, String> {
        let validated = validate_rel_path(rel_path).map_err(|e| e.to_string())?;
        reject_symlinks_under_root(project_root, &validated)?;
        let full = project_root.join(&validated);
        let (previous_disk, disk_bytes) = read_verified_file(&full)?;
        if let Some(expected) = expected_disk_sha {
            let actual = content_sha256_hex(disk_bytes.as_deref().unwrap_or(b""));
            if actual != expected {
                return Err(
                    "File changed on disk since review opened; refresh before reverting"
                        .to_string(),
                );
            }
        }
        let rv = self
            .review_scopes
            .get_mut(scope)
            .ok_or_else(|| "no review state for scope".to_string())?;
        let baseline_state = rv
            .baselines
            .get(rel_path)
            .cloned()
            .ok_or_else(|| format!("no baseline captured for {rel_path}"))?;
        let baseline = match &baseline_state {
            BaselineState::Existing(orig) => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                durable_atomic_write(&full, orig.as_bytes()).map_err(|e| e.to_string())?;
                Some(orig.clone())
            }
            BaselineState::Created => {
                match fs::remove_file(&full) {
                    Ok(()) => {}
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.to_string()),
                }
                None
            }
            BaselineState::Unknown => {
                return Err(format!(
                    "cannot revert {rel_path}: pre-edit baseline is unknown"
                ));
            }
        };
        rv.baselines.remove(rel_path);
        rv.modified.remove(rel_path);
        rv.accepted_hashes.remove(rel_path);
        rv.git_backed_paths.remove(rel_path);
        self.clear_last_snapshot_for_scope(scope, Some(rel_path));
        Ok(FileRevertOutcome {
            rel_path: rel_path.to_string(),
            previous_disk,
            baseline,
        })
    }

    /// Fail-closed file revert verifying no symlinks, inode stability, and expected disk digest.
    pub fn revert_file_checked(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
        expected_disk_sha: Option<&str>,
    ) -> Result<FileRevertOutcome, String> {
        let scope = self.scope_for_terminal(terminal_id);
        self.revert_file_checked_in_scope(&scope, project_root, rel_path, expected_disk_sha)
    }
}

fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "edit"
            | "edit_file"
            | "write"
            | "write_file"
            | "create_file"
            | "apply_patch"
            | "delete_file"
            | "rename_file"
    )
}

fn normalize_project_rel(project_root: &Path, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let p = Path::new(trimmed);
    let rel = if p.is_absolute() {
        p.strip_prefix(project_root).ok()?.to_path_buf()
    } else {
        p.to_path_buf()
    };
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() || s.starts_with('/') || s.split('/').any(|c| c == "..") {
        return None;
    }
    validate_rel_path(&s).ok()?;
    Some(s)
}

fn read_verified_file(path: &Path) -> Result<(Option<String>, Option<Vec<u8>>), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((None, None)),
        Err(e) => return Err(e.to_string()),
    };
    if meta.file_type().is_symlink() {
        return Err(format!("Refusing to revert symlink: {}", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("Target is not a regular file: {}", path.display()));
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    let opened = file.metadata().map_err(|e| e.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if opened.dev() != meta.dev() || opened.ino() != meta.ino() {
            return Err("File replaced concurrently during revert check".to_string());
        }
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    let text = if bytes.len() <= MAX_SNAPSHOT_BYTES {
        String::from_utf8(bytes.clone()).ok()
    } else {
        None
    };
    Ok((text, Some(bytes)))
}

fn capture_disk_baseline(path: &Path) -> BaselineState {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return BaselineState::Created,
        Err(_) => return BaselineState::Unknown,
    };
    if !meta.file_type().is_file() || meta.len() as usize > MAX_SNAPSHOT_BYTES {
        return BaselineState::Unknown;
    }
    fs::read_to_string(path)
        .map(BaselineState::Existing)
        .unwrap_or(BaselineState::Unknown)
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SNAPSHOT_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

#[cfg(test)]
#[path = "timeline_tests.rs"]
mod tests;
