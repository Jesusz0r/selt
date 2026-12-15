//! Session Timeline & Change Review domain store (`v0.1.80:timeline.ts`,
//! `electron/main/change-review.ts`, `electron/review-revert.ts`).
//!
//! Tracks per-terminal timeline dots (capped at `MAX_TIMELINE_EVENTS = 400`),
//! pre-run file baselines captured before edits, lazy/in-memory file snapshots,
//! and fail-closed per-hunk and whole-file Accept / Revert / Undo operations.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use selt_shared::durable_write::durable_atomic_write;
use selt_shared::review_hunk::{
    HunkDirection, ReviewHunkSpec, ReviewHunkView, apply_hunk_replacement, compute_review_hunks,
};

use crate::sidecar::{SidecarEvent, SidecarEventKind};
use crate::workspace::validate_rel_path;

pub const MAX_TIMELINE_EVENTS: usize = 400;
const MAX_SNAPSHOT_BYTES: usize = 512 * 1024;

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
}

#[derive(Default)]
struct TerminalTimelineState {
    next_seq: u64,
    events: VecDeque<TimelineEvent>,
    /// `rel_path -> Some(pre_run_text)` or `None` if file did not exist pre-run.
    baselines: BTreeMap<String, Option<String>>,
    modified: BTreeMap<String, ReviewedFile>,
}

impl TerminalTimelineState {
    fn push_event(&mut self, mut ev: TimelineEvent) -> u64 {
        self.next_seq += 1;
        ev.seq = self.next_seq;
        let seq = ev.seq;
        if self.events.len() >= MAX_TIMELINE_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(ev);
        seq
    }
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

#[derive(Default)]
pub struct TimelineReviewStore {
    by_terminal: BTreeMap<String, TerminalTimelineState>,
}

impl TimelineReviewStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remove_terminal(&mut self, terminal_id: &str) {
        self.by_terminal.remove(terminal_id);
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

    pub fn modified_files(&self, terminal_id: &str) -> Vec<&ReviewedFile> {
        self.by_terminal
            .get(terminal_id)
            .map(|st| st.modified.values().collect())
            .unwrap_or_default()
    }

    pub fn modified_count(&self, terminal_id: &str) -> usize {
        self.by_terminal
            .get(terminal_id)
            .map(|st| st.modified.len())
            .unwrap_or(0)
    }

    pub fn reviewed_file(&self, terminal_id: &str, rel_path: &str) -> Option<&ReviewedFile> {
        self.by_terminal
            .get(terminal_id)
            .and_then(|st| st.modified.get(rel_path))
    }

    /// Capture the pre-edit baseline for `rel_path` if not already anchored for this terminal.
    pub fn capture_baseline_if_missing(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) {
        let Some(norm) = normalize_project_rel(project_root, rel_path) else {
            return;
        };
        let st = self.by_terminal.entry(terminal_id.to_string()).or_default();
        if st.baselines.contains_key(&norm) {
            return;
        }
        let baseline = read_bounded_utf8(&project_root.join(&norm));
        st.baselines.insert(norm, baseline);
    }

    /// Record a structured sidecar event from an agent terminal.
    pub fn record_sidecar_event(&mut self, project_root: Option<&Path>, event: &SidecarEvent) {
        let now = now_ms();
        match &event.kind {
            SidecarEventKind::AgentStart { run_id } => {
                let st = self
                    .by_terminal
                    .entry(event.terminal_id.clone())
                    .or_default();
                st.push_event(TimelineEvent {
                    seq: 0,
                    timestamp_ms: now,
                    terminal_id: event.terminal_id.clone(),
                    kind: TimelineEventKind::AgentStart {
                        run_id: run_id.clone(),
                    },
                    snapshot_content: None,
                    state_id: None,
                });
            }
            SidecarEventKind::ToolStart { name, path } => {
                if is_mutating_tool(name)
                    && let (Some(root), Some(raw_path)) = (project_root, path.as_deref())
                {
                    self.capture_baseline_if_missing(&event.terminal_id, root, raw_path);
                }
            }
            SidecarEventKind::ToolEnd { name, ok, path } => {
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
                if *ok
                    && is_mutating_tool(name)
                    && let Some(rel) = rel_path.as_deref()
                {
                    let baseline = st.baselines.entry(rel.to_string()).or_insert(None).clone();
                    let status = match (&baseline, &snapshot) {
                        (None, Some(_)) => ReviewFileStatus::Created,
                        (Some(_), None) => ReviewFileStatus::Deleted,
                        _ => ReviewFileStatus::Modified,
                    };
                    if baseline.as_deref() == snapshot.as_deref() {
                        st.modified.remove(rel);
                    } else {
                        st.modified.insert(
                            rel.to_string(),
                            ReviewedFile {
                                rel_path: rel.to_string(),
                                status,
                                baseline,
                                last_modified_ms: now,
                            },
                        );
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
                });
            }
            SidecarEventKind::AgentSettled { outcome } => {
                let st = self
                    .by_terminal
                    .entry(event.terminal_id.clone())
                    .or_default();
                st.push_event(TimelineEvent {
                    seq: 0,
                    timestamp_ms: now,
                    terminal_id: event.terminal_id.clone(),
                    kind: TimelineEventKind::AgentSettled {
                        outcome: outcome.clone(),
                    },
                    snapshot_content: None,
                    state_id: None,
                });
            }
            _ => {}
        }
    }

    /// Record a filesystem watcher change while an agent run is active.
    pub fn record_disk_change(&mut self, terminal_id: &str, project_root: &Path, rel_path: &str) {
        let Some(norm) = normalize_project_rel(project_root, rel_path) else {
            return;
        };
        let snapshot = read_bounded_utf8(&project_root.join(&norm));
        let now = now_ms();
        let st = self.by_terminal.entry(terminal_id.to_string()).or_default();
        if let Some(existing) = st.baselines.get(&norm).cloned() {
            let status = match (&existing, &snapshot) {
                (None, Some(_)) => ReviewFileStatus::Created,
                (Some(_), None) => ReviewFileStatus::Deleted,
                _ => ReviewFileStatus::Modified,
            };
            if existing.as_deref() == snapshot.as_deref() {
                st.modified.remove(&norm);
            } else {
                st.modified.insert(
                    norm.clone(),
                    ReviewedFile {
                        rel_path: norm.clone(),
                        status,
                        baseline: existing,
                        last_modified_ms: now,
                    },
                );
            }
        }
        st.push_event(TimelineEvent {
            seq: 0,
            timestamp_ms: now,
            terminal_id: terminal_id.to_string(),
            kind: TimelineEventKind::DiskChange { rel_path: norm },
            snapshot_content: snapshot,
            state_id: None,
        });
    }

    /// Compute current per-hunk diff for a reviewed file against disk content.
    pub fn hunks_for_file(
        &self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) -> Result<(String, String, Vec<ReviewHunkView>), String> {
        let reviewed = self
            .reviewed_file(terminal_id, rel_path)
            .ok_or_else(|| format!("no review state for {rel_path}"))?;
        let baseline = reviewed.baseline.clone().unwrap_or_default();
        let full = project_root.join(validate_rel_path(rel_path).map_err(|e| e.to_string())?);
        let current = read_bounded_utf8(&full).unwrap_or_default();
        let hunks = compute_review_hunks(&baseline, &current);
        Ok((baseline, current, hunks))
    }

    /// Fold one hunk into the stored baseline (`v0.1.80:acceptReviewHunkOnInstance`).
    pub fn accept_hunk(
        &mut self,
        terminal_id: &str,
        rel_path: &str,
        disk_text: &str,
        hunk: &ReviewHunkSpec,
    ) -> Result<HunkAcceptOutcome, String> {
        let st = self
            .by_terminal
            .get_mut(terminal_id)
            .ok_or_else(|| "no review state for terminal".to_string())?;
        let current_baseline = st
            .baselines
            .get(rel_path)
            .and_then(|b| b.as_deref())
            .unwrap_or("");
        let next_baseline =
            apply_hunk_replacement(current_baseline, disk_text, hunk, HunkDirection::Accept)?;
        st.baselines
            .insert(rel_path.to_string(), Some(next_baseline.clone()));
        if next_baseline == disk_text {
            st.modified.remove(rel_path);
            return Ok(HunkAcceptOutcome {
                baseline: next_baseline,
                fully_accepted: true,
            });
        }
        if let Some(entry) = st.modified.get_mut(rel_path) {
            entry.baseline = Some(next_baseline.clone());
            entry.status = ReviewFileStatus::Modified;
        }
        Ok(HunkAcceptOutcome {
            baseline: next_baseline,
            fully_accepted: false,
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
        let full = project_root.join(validate_rel_path(rel_path).map_err(|e| e.to_string())?);
        let st = self
            .by_terminal
            .get_mut(terminal_id)
            .ok_or_else(|| "no review state for terminal".to_string())?;
        let baseline = st
            .baselines
            .get(rel_path)
            .and_then(|b| b.as_deref())
            .ok_or_else(|| "no baseline captured for this file".to_string())?;
        let next_disk = apply_hunk_replacement(baseline, disk_text, hunk, HunkDirection::Revert)?;
        durable_atomic_write(&full, next_disk.as_bytes()).map_err(|e| e.to_string())?;
        if next_disk == baseline {
            st.baselines.remove(rel_path);
            st.modified.remove(rel_path);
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

    /// Accept all current changes in `rel_path` and remove it from pending review.
    pub fn accept_file(&mut self, terminal_id: &str, rel_path: &str) {
        if let Some(st) = self.by_terminal.get_mut(terminal_id) {
            st.modified.remove(rel_path);
            st.baselines.remove(rel_path);
        }
    }

    /// Revert an entire reviewed file back to its pre-run baseline (or remove it if newly created).
    pub fn revert_file(
        &mut self,
        terminal_id: &str,
        project_root: &Path,
        rel_path: &str,
    ) -> Result<FileRevertOutcome, String> {
        let full = project_root.join(validate_rel_path(rel_path).map_err(|e| e.to_string())?);
        let st = self
            .by_terminal
            .get_mut(terminal_id)
            .ok_or_else(|| "no review state for terminal".to_string())?;
        let baseline = st
            .baselines
            .get(rel_path)
            .cloned()
            .ok_or_else(|| format!("no baseline captured for {rel_path}"))?;
        let previous_disk = read_bounded_utf8(&full);
        match baseline {
            Some(orig) => {
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                durable_atomic_write(&full, orig.as_bytes()).map_err(|e| e.to_string())?;
            }
            None => match fs::remove_file(&full) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            },
        }
        st.baselines.remove(rel_path);
        st.modified.remove(rel_path);
        Ok(FileRevertOutcome {
            rel_path: rel_path.to_string(),
            previous_disk,
        })
    }
}

fn is_mutating_tool(name: &str) -> bool {
    matches!(
        name,
        "edit" | "edit_file" | "write_file" | "delete_file" | "rename_file"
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

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() as usize > MAX_SNAPSHOT_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_root(label: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("selt-timeline-{label}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn sidecar_lifecycle_captures_baseline_snapshot_and_supports_hunk_and_file_revert() {
        let root = temp_root("lifecycle");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/app.rs"), "fn a() {}\nfn b() {}\nfn c() {}\n").unwrap();

        let mut store = TimelineReviewStore::new();
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::AgentStart {
                    run_id: Some("run-1".into()),
                },
            },
        );
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolStart {
                    name: "edit_file".into(),
                    path: Some("src/app.rs".into()),
                },
            },
        );

        // Tool modifies file on disk.
        let edited = "fn a() { 1 }\nfn b() {}\nfn c() { 3 }\n";
        fs::write(root.join("src/app.rs"), edited).unwrap();
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/app.rs".into()),
                },
            },
        );

        assert_eq!(store.events_for("term-1").len(), 2);
        assert_eq!(store.modified_count("term-1"), 1);
        let (_, _, hunks) = store.hunks_for_file("term-1", &root, "src/app.rs").unwrap();
        assert_eq!(hunks.len(), 2);

        // Accept first hunk -> baseline advances, still 1 hunk left.
        let acc = store
            .accept_hunk("term-1", "src/app.rs", edited, &hunks[0].spec)
            .unwrap();
        assert!(!acc.fully_accepted);
        let (_, cur2, hunks2) = store.hunks_for_file("term-1", &root, "src/app.rs").unwrap();
        assert_eq!(hunks2.len(), 1);

        // Revert remaining hunk -> disk matches accepted baseline, review entry cleared.
        let rev = store
            .revert_hunk("term-1", &root, "src/app.rs", &cur2, &hunks2[0].spec)
            .unwrap();
        assert!(rev.fully_reverted);
        assert_eq!(store.modified_count("term-1"), 0);
        assert_eq!(
            fs::read_to_string(root.join("src/app.rs")).unwrap(),
            "fn a() { 1 }\nfn b() {}\nfn c() {}\n"
        );

        // Newly created file revert removes the file and returns previous content for Undo.
        store.capture_baseline_if_missing("term-1", &root, "src/new.rs");
        fs::write(root.join("src/new.rs"), "pub const X: i32 = 1;\n").unwrap();
        store.record_sidecar_event(
            Some(&root),
            &SidecarEvent {
                terminal_id: "term-1".into(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "write_file".into(),
                    ok: true,
                    path: Some("src/new.rs".into()),
                },
            },
        );
        assert_eq!(
            store.reviewed_file("term-1", "src/new.rs").unwrap().status,
            ReviewFileStatus::Created
        );
        let outcome = store.revert_file("term-1", &root, "src/new.rs").unwrap();
        assert_eq!(
            outcome.previous_disk.as_deref(),
            Some("pub const X: i32 = 1;\n")
        );
        assert!(!root.join("src/new.rs").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn timeline_evicts_oldest_past_400_cap_and_steps_clamped() {
        let mut store = TimelineReviewStore::new();
        for i in 0..420 {
            store.record_sidecar_event(
                None,
                &SidecarEvent {
                    terminal_id: "term-1".into(),
                    generation: 1,
                    kind: SidecarEventKind::ToolEnd {
                        name: format!("tool-{i}"),
                        ok: true,
                        path: None,
                    },
                },
            );
        }
        let evs = store.events_for("term-1");
        assert_eq!(evs.len(), MAX_TIMELINE_EVENTS);
        assert_eq!(evs.first().unwrap().seq, 21);
        assert_eq!(evs.last().unwrap().seq, 420);
        assert_eq!(step_timeline_index(3, 0, -1), None);
        assert_eq!(step_timeline_index(3, 0, 1), Some(1));
        assert_eq!(step_timeline_index(3, 2, 1), None);
    }
}
