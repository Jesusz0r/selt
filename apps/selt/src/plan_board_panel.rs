//! Plan Board & Task Dispatch pane (`v0.1.80:electron/plan-board.ts`).
//!
//! Parses project plan tasks (`PLAN.md`, `TODO.md`, `.selt/plan.md`) via
//! `selt_runtime::plan_board::parse_plan_tasks`, tracks live file-edit progress
//! via `mark_plan_progress`, lets users add/toggle tasks, and dispatches tasks
//! directly to the active agent terminal. Zero FS I/O inside `view()`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Instant;

use rune::TextEdit;
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::leases::WriteLeaseId;
use selt_runtime::plan_board::{
    BoardNote, BoardNoteKind, BoardNotesStore, BoardSessionEntry, BoardSessionStatus, PlanTask,
    PlanTaskState, PlanWaitMode, PlanWaitTarget, format_plan_task_markdown_body,
    mark_plan_progress, parse_human_board_note_input, parse_plan_tasks,
    preserve_task_collab_metadata, strip_plan_task_dag_markers, strip_plan_task_reviewer_marker,
};
use selt_runtime::project_claims::ProjectClaimsRegistry;
use selt_runtime::scheduler::ScheduleRunner;
use selt_runtime::subagent_host::SubagentHost;
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::session_inbox::{PeerHopTracker, SessionInboxMessage};
use selt_shared::subagent_approval::SubagentApprovalRequest;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState, RightPane};
use crate::external_inbox::{BgExternalDrainResult, BgInboxEnqueued, PendingExternalSubmit};
use crate::plan_board_workers::{DispatchedWorker, default_subagent_host};

const PLAN_CANDIDATE_FILES: [&str; 3] = ["PLAN.md", ".selt/plan.md", "TODO.md"];

fn update_plan_markdown_preserving_prose(
    existing: &str,
    tasks: &[PlanTask],
    removed_texts: &[&str],
) -> String {
    if existing.trim().is_empty() {
        if tasks.is_empty() {
            return String::new();
        }
        let mut md = String::from("## Plan\n");
        for task in tasks {
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            md.push_str(&format!(
                "- [{box_ch}] {}\n",
                format_plan_task_markdown_body(task)
            ));
        }
        return md;
    }

    let mut matched = vec![false; tasks.len()];
    let mut lines: Vec<String> = Vec::new();
    let mut last_task_line: Option<usize> = None;

    for raw_line in existing.lines() {
        let mut line = raw_line.to_string();
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        let trimmed = &line[indent_len..];
        let bullet_rest = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "));
        if let Some(rest) = bullet_rest {
            let body = rest
                .strip_prefix("[ ] ")
                .or_else(|| rest.strip_prefix("[x] "))
                .or_else(|| rest.strip_prefix("[X] "))
                .unwrap_or(rest)
                .trim();
            let stripped_body = strip_plan_task_dag_markers(body);
            let stripped_no_rev = strip_plan_task_reviewer_marker(&stripped_body);
            if let Some((tidx, task)) = tasks.iter().enumerate().find(|(i, t)| {
                !matched[*i]
                    && (t.text.trim() == body
                        || format_plan_task_markdown_body(t) == body
                        || t.text.trim() == stripped_body
                        || t.text.trim() == stripped_no_rev)
            }) {
                matched[tidx] = true;
                last_task_line = Some(lines.len());
                let box_ch = if task.state == PlanTaskState::Done {
                    "x"
                } else {
                    " "
                };
                line = format!(
                    "{indent}- [{box_ch}] {}",
                    format_plan_task_markdown_body(task)
                );
            } else if removed_texts.iter().any(|r| {
                r.trim() == body || r.trim() == stripped_body || r.trim() == stripped_no_rev
            }) {
                continue;
            }
        }
        lines.push(line);
    }

    let mut new_lines: Vec<String> = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        if !matched[i] {
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            new_lines.push(format!(
                "- [{box_ch}] {}",
                format_plan_task_markdown_body(task)
            ));
        }
    }
    if !new_lines.is_empty() {
        if let Some(pos) = last_task_line {
            let insert_at = pos + 1;
            for (offset, nl) in new_lines.into_iter().enumerate() {
                lines.insert(insert_at + offset, nl);
            }
        } else {
            if !lines.is_empty() && !lines.last().is_some_and(|l| l.is_empty()) {
                lines.push(String::new());
            }
            lines.extend(new_lines);
        }
    }

    if lines.is_empty() {
        return String::new();
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

const MAX_PEER_EXCHANGES: usize = 30;
const MAX_PEER_SUMMARY_CHARS: usize = 400;
static NEXT_PEER_EXCHANGE_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PlanBoardTab {
    Sessions,
    Notes,
    Messages,
    Tasks,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PlanNoteFilter {
    #[default]
    All,
    Contract,
    Decision,
    Question,
    Status,
    Blocker,
}

pub(crate) fn format_elapsed_short(ts_ms: u64, now_ms: u64) -> String {
    if ts_ms == 0 {
        return "now".to_string();
    }
    let elapsed_ms = now_ms.saturating_sub(ts_ms);
    if elapsed_ms < 60_000 {
        "now".to_string()
    } else if elapsed_ms < 3_600_000 {
        format!("{}m", elapsed_ms / 60_000)
    } else if elapsed_ms < 86_400_000 {
        format!("{}h", elapsed_ms / 3_600_000)
    } else {
        format!("{}d", elapsed_ms / 86_400_000)
    }
}

pub(crate) fn format_elapsed_ago(ts_ms: u64, now_ms: u64) -> String {
    let short = format_elapsed_short(ts_ms, now_ms);
    if short == "now" {
        short
    } else {
        format!("{short} ago")
    }
}

pub(crate) fn short_session_label(title: &str, is_parent: bool) -> String {
    let trimmed = title.trim();
    if let Some((prefix, _)) = trimmed.split_once('·') {
        let p = prefix.trim();
        let len = p.chars().count();
        if (1..=8).contains(&len) {
            return p.to_string();
        }
    }
    if is_parent {
        return "Root".to_string();
    }
    if trimmed.is_empty() {
        return "Agent".to_string();
    }
    if trimmed.chars().count() > 10 {
        let mut s: String = trimmed.chars().take(9).collect();
        s.push('…');
        s
    } else {
        trimmed.to_string()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PeerExchangeEvent {
    pub(crate) id: u64,
    pub(crate) project_key: String,
    pub(crate) from_terminal_id: Option<String>,
    pub(crate) from_title: String,
    pub(crate) to_terminal_id: String,
    pub(crate) to_title: String,
    pub(crate) summary: String,
    pub(crate) timestamp_ms: u64,
}

impl PeerExchangeEvent {
    pub(crate) fn new(
        project_key: String,
        from_terminal_id: Option<String>,
        from_title: String,
        to_terminal_id: String,
        to_title: String,
        raw_summary: &str,
    ) -> Self {
        let collapsed: String = raw_summary
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let summary = if collapsed.chars().count() > MAX_PEER_SUMMARY_CHARS {
            let mut trunc: String = collapsed.chars().take(MAX_PEER_SUMMARY_CHARS - 1).collect();
            trunc.push('…');
            trunc
        } else {
            collapsed
        };
        Self {
            id: NEXT_PEER_EXCHANGE_ID.fetch_add(1, Ordering::Relaxed),
            project_key,
            from_terminal_id,
            from_title,
            to_terminal_id,
            to_title,
            summary,
            timestamp_ms: crate::schedules_runner::now_epoch_ms(),
        }
    }
}

pub(crate) struct ReopenBoardWorkingUpdate {
    pub(crate) project_key: String,
    pub(crate) terminal_id: String,
    pub(crate) session_id: Option<String>,
    pub(crate) title: String,
    pub(crate) task: PlanTask,
}

pub(crate) type PendingWaitEvidenceMap = Arc<Mutex<BTreeMap<(String, u64), Vec<WaitBufferEntry>>>>;

#[derive(Debug, Clone)]
pub(crate) struct WaitBufferEntry {
    pub(crate) task_id: String,
    pub(crate) source_tid: Option<String>,
    pub(crate) line: String,
    pub(crate) touched_files: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct WaitBufferUpdate {
    pub(crate) waiter_tid: String,
    pub(crate) wait_gen: u64,
    pub(crate) entry: WaitBufferEntry,
}

#[derive(Debug, Clone)]
pub(crate) struct PlanWaitRegistration {
    pub(crate) wait_gen: u64,
    pub(crate) mode: PlanWaitMode,
    pub(crate) target: PlanWaitTarget,
    pub(crate) initial_task_ids: Vec<String>,
    /// `(task_id_lower, summary_line)` buffered while waiting on remaining batch tasks.
    pub(crate) buffered_outcomes: Vec<(String, String)>,
    /// `(task_id_lower, source_tid, touched_files)` keyed per buffered task so `remove_outcome`
    /// drops stale touched paths and edited-peer attribution cleanly if a task is reopened.
    pub(crate) buffered_task_edits: Vec<(String, Option<String>, Vec<String>)>,
}

impl PlanWaitRegistration {
    pub(crate) fn record_outcome(
        &mut self,
        task_id: &str,
        source_tid: Option<&str>,
        line: String,
        touched: &[String],
    ) {
        let key = task_id.to_ascii_lowercase();
        if let Some((_, existing)) = self.buffered_outcomes.iter_mut().find(|(k, _)| *k == key) {
            *existing = line;
        } else {
            self.buffered_outcomes.push((key.clone(), line));
        }
        let clean_tid = source_tid
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let clean_touched: Vec<String> = touched.iter().take(64).cloned().collect();
        if !clean_touched.is_empty() {
            if let Some((_, existing_tid, existing_paths)) = self
                .buffered_task_edits
                .iter_mut()
                .find(|(k, _, _)| *k == key)
            {
                *existing_tid = clean_tid;
                *existing_paths = clean_touched;
            } else {
                self.buffered_task_edits
                    .push((key, clean_tid, clean_touched));
            }
        }
    }

    pub(crate) fn remove_outcome(&mut self, task_id: &str) {
        let key = task_id.to_ascii_lowercase();
        self.buffered_outcomes.retain(|(k, _)| *k != key);
        self.buffered_task_edits.retain(|(k, _, _)| *k != key);
    }

    pub(crate) fn buffered_touched_paths(&self) -> Vec<String> {
        let mut paths = Vec::new();
        for (_, _, task_paths) in &self.buffered_task_edits {
            for path in task_paths {
                if paths.len() >= 64 {
                    return paths;
                }
                if !paths.contains(path) {
                    paths.push(path.clone());
                }
            }
        }
        paths
    }

    pub(crate) fn buffered_edited_peers(&self) -> Vec<String> {
        let mut peers = Vec::new();
        for (_, source_tid, task_paths) in &self.buffered_task_edits {
            if task_paths.is_empty() {
                continue;
            }
            if let Some(stid) = source_tid
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && !peers.iter().any(|p| p == stid)
            {
                if peers.len() >= 32 {
                    return peers;
                }
                peers.push(stid.to_string());
            }
        }
        peers
    }
}

#[derive(Debug, Clone)]
pub(crate) struct BgExternalHopRecord {
    pub(crate) source_tid: String,
    pub(crate) target_key: String,
    pub(crate) hop: u8,
    /// `terminal_edit_seq[source_tid]` at enqueue time; skip applying if the source edited
    /// disk while the background write was in flight.
    pub(crate) source_edit_seq: u64,
    /// `(peer_tid, terminal_edit_seq[peer_tid])` at enqueue time for peer-directed keys.
    pub(crate) peer_edit_seq: Option<(String, u64)>,
}

pub(crate) struct BgSessionSendOutcome {
    pub(crate) ok: bool,
    pub(crate) target_tid: String,
    pub(crate) dedupe_key: Option<(String, String, u64)>,
    pub(crate) rollback_waiter_tid: Option<String>,
    pub(crate) disarm_parent_tid: Option<String>,
    pub(crate) peer_exchange: Option<PeerExchangeEvent>,
    pub(crate) reopen_working: Option<ReopenBoardWorkingUpdate>,
    pub(crate) external_hop_record: Option<BgExternalHopRecord>,
    pub(crate) reset_reviewer_hops_pairs: Vec<(String, String)>,
    pub(crate) ack_peer_edit_pairs: Vec<(String, String, Option<u64>)>,
    pub(crate) record_review_sidecar_offset: Option<(String, u64)>,
    pub(crate) advance_round_sidecar_offset: Option<(String, u64)>,
    pub(crate) reset_round_evidence_tid: Option<String>,
    pub(crate) append_wait_buffer: Option<Vec<WaitBufferUpdate>>,
}

pub(crate) struct BgReviewerSpawnRequest {
    pub(crate) source_project: String,
    pub(crate) source_tid: String,
    pub(crate) source_sid: Option<String>,
    pub(crate) source_title: String,
    pub(crate) task_index: usize,
    pub(crate) spawn_key: String,
    pub(crate) task_snapshot: PlanTask,
    pub(crate) review_round: u32,
    pub(crate) summary: String,
    pub(crate) evidence: crate::session_messaging::VerifiedWorkEvidence,
    pub(crate) reviewer_target: String,
    pub(crate) reviewer_model: Option<String>,
    pub(crate) released_claims: usize,
    pub(crate) review_target_key: String,
    pub(crate) hop: u8,
    pub(crate) reply_tx: mpsc::Sender<CliControlResponse>,
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub(crate) struct TestReviewerSpawnArgs {
    pub(crate) project_key: String,
    pub(crate) parent_tid: String,
    pub(crate) target: String,
    pub(crate) model: Option<String>,
    pub(crate) title: String,
    pub(crate) prompt: String,
}

#[cfg(test)]
pub(crate) type TestReviewerSpawner = Box<
    dyn FnMut(
            &mut AppState,
            &TestReviewerSpawnArgs,
        ) -> Result<(String, Option<String>, String), String>
        + Send,
>;

pub(crate) struct BgSessionCloseCheck {
    pub(crate) target_tid: String,
    pub(crate) source_project: String,
    pub(crate) source_tid: Option<String>,
    pub(crate) source_sid: Option<String>,
    pub(crate) has_pending_inbox: bool,
    pub(crate) reply_tx: mpsc::Sender<CliControlResponse>,
}

pub(crate) struct BgInboxReadResult {
    pub(crate) terminal_id: String,
    pub(crate) drained: bool,
    pub(crate) messages: Vec<SessionInboxMessage>,
    pub(crate) disk_drained: usize,
    pub(crate) remaining_on_disk: usize,
    pub(crate) reply_tx: mpsc::Sender<CliControlResponse>,
}

pub(crate) struct PlanBoardUiState {
    pub(crate) source_file: Option<String>,
    pub(crate) tasks: Vec<PlanTask>,
    /// Cached `(source_file, tasks)` for non-active projects so background projects
    /// support full `plan_task_*` DAG mutations and preserve live task state across switches.
    pub(crate) project_tasks: BTreeMap<String, (Option<String>, Vec<PlanTask>)>,
    /// Target runtime for UI Plan Board dispatch (`"agent"`, `"claude"`, `"codex"`, `"muse"`, `"grok"`, `"gemini"`).
    pub(crate) dispatch_target: String,
    pub(crate) new_task_input: TextEdit,
    pub(crate) board_sessions: Vec<BoardSessionEntry>,
    pub(crate) plan_wait_registrations: BTreeMap<String, PlanWaitRegistration>,
    /// FIFO-shared pending evidence buffered on `selt-project-claims-io` keyed by `(waiter_tid, wait_gen)`.
    pub(crate) plan_wait_pending_evidence: PendingWaitEvidenceMap,
    pub(crate) collab_grace_until: BTreeMap<String, Instant>,
    pub(crate) board_notes: Vec<BoardNote>,
    pub(crate) board_notes_store: Option<BoardNotesStore>,
    pub(crate) loaded_note_projects: HashSet<String>,
    pub(crate) board_notes_load_errors: BTreeMap<String, String>,
    pub(crate) paused_collab_projects: HashSet<String>,
    pub(crate) peer_exchanges: VecDeque<PeerExchangeEvent>,
    pub(crate) active_tab: Option<PlanBoardTab>,
    pub(crate) note_filter: PlanNoteFilter,
    pub(crate) notes_composer_open: bool,
    pub(crate) bg_notes_writer_tx: Option<mpsc::Sender<(PathBuf, Vec<u8>)>>,
    pub(crate) expanded_note_ids: HashSet<String>,
    pub(crate) expanded_session_file_ids: HashSet<String>,
    pub(crate) new_note_topic_input: TextEdit,
    pub(crate) new_note_kind: Option<BoardNoteKind>,
    pub(crate) new_note_input: TextEdit,
    pub(crate) subagent_host: SubagentHost,
    pub(crate) project_claims: ProjectClaimsRegistry,
    pub(crate) scheduler: ScheduleRunner,
    pub(crate) workers: BTreeMap<String, DispatchedWorker>,
    pub(crate) agent_leases: BTreeMap<String, WriteLeaseId>,
    pub(crate) terminal_tool_outcomes: BTreeMap<String, BTreeMap<String, bool>>,
    /// Per-handoff-turn touched paths `(rel_path, first_op_was_write)` for external CLI tabs.
    pub(crate) external_handoff_touched: BTreeMap<String, Vec<(String, bool)>>,
    /// Per-handoff-turn `(passed, failed)` shell check counts for external CLI tabs.
    pub(crate) external_handoff_bash_checks: BTreeMap<String, (usize, usize)>,
    /// Starting byte offset into `<events_dir>/<tid>.jsonl` for the active work round.
    pub(crate) terminal_round_sidecar_offset: BTreeMap<String, u64>,
    /// Last scanned end byte offset into `<events_dir>/<tid>.jsonl` on `plan_submit_review`.
    pub(crate) terminal_last_review_sidecar_offset: BTreeMap<String, u64>,
    pub(crate) recent_session_sends: VecDeque<(String, String, u64, Instant)>,
    pub(crate) peer_hop_tracker: PeerHopTracker,
    /// Monotonic edit counter incremented on each verified disk file edit per terminal.
    pub(crate) terminal_edit_seq: BTreeMap<String, u64>,
    /// Up to 8 recent relative file paths edited by a terminal (used to propagate bilateral edit resets).
    pub(crate) terminal_recent_edit_paths: BTreeMap<String, Vec<String>>,
    /// Directed `(editor_tid, observer_tid) -> last observed edit_seq` so each peer observes bilateral progress once per edit.
    pub(crate) pair_acked_edit_seq: BTreeMap<(String, String), u64>,
    pub(crate) external_inbox_on_disk: BTreeMap<String, usize>,
    pub(crate) pending_inbox_writes: BTreeMap<String, usize>,
    pub(crate) external_inbox_last_enqueued_at: BTreeMap<String, Instant>,
    pub(crate) external_deferred_settle_outcome: BTreeMap<String, String>,
    pub(crate) external_pending_delivery: BTreeMap<String, Vec<SessionInboxMessage>>,
    pub(crate) external_drain_in_flight: HashSet<String>,
    pub(crate) external_pending_submits: BTreeMap<String, PendingExternalSubmit>,
    pub(crate) bg_external_drain_tx: mpsc::Sender<BgExternalDrainResult>,
    pub(crate) bg_external_drain_rx: mpsc::Receiver<BgExternalDrainResult>,
    pub(crate) bg_external_inbox_tx: mpsc::Sender<BgInboxEnqueued>,
    pub(crate) bg_external_inbox_rx: mpsc::Receiver<BgInboxEnqueued>,
    #[cfg(test)]
    pub(crate) test_external_pty_writes: Vec<(String, Vec<u8>)>,
    pub(crate) delegated_usage_by_parent: std::collections::HashMap<
        String,
        std::collections::BTreeMap<String, selt_shared::usage::UsageTotals>,
    >,
    pub(crate) bg_session_send_tx: mpsc::Sender<BgSessionSendOutcome>,
    pub(crate) bg_session_send_rx: mpsc::Receiver<BgSessionSendOutcome>,
    pub(crate) bg_reviewer_spawn_tx: mpsc::Sender<BgReviewerSpawnRequest>,
    pub(crate) bg_reviewer_spawn_rx: mpsc::Receiver<BgReviewerSpawnRequest>,
    pub(crate) pending_reviewer_spawns: HashSet<(String, String)>,
    #[cfg(test)]
    pub(crate) test_reviewer_spawner: Option<TestReviewerSpawner>,
    pub(crate) bg_session_close_tx: mpsc::Sender<BgSessionCloseCheck>,
    pub(crate) bg_session_close_rx: mpsc::Receiver<BgSessionCloseCheck>,
    pub(crate) bg_inbox_read_tx: mpsc::Sender<BgInboxReadResult>,
    pub(crate) bg_inbox_read_rx: mpsc::Receiver<BgInboxReadResult>,
    pub(crate) deferred_inbox_reads: Vec<selt_runtime::cli_server::PendingCliCommand>,
    pub(crate) bg_claims_writer_tx:
        Option<mpsc::Sender<crate::project_claims_ipc::BgProjectClaimsOp>>,
    pub(crate) pending_approvals: Vec<SubagentApprovalRequest>,
    pub(crate) selected_approval_request_id: Option<String>,
    pub(crate) bg_approvals_rx: Option<mpsc::Receiver<Vec<SubagentApprovalRequest>>>,
    pub(crate) pending_async_subagent_wakeups: Vec<(
        String,
        selt_shared::subagent_wire::SubagentResultFile,
        Instant,
    )>,
    pub(crate) next_worker_seq: u64,
    pub(crate) markers_swept: bool,
    pub(crate) last_approval_poll: Option<Instant>,
    pub(crate) last_schedule_poll: Option<Instant>,
}

impl Default for PlanBoardUiState {
    fn default() -> Self {
        let (bg_session_send_tx, bg_session_send_rx) = mpsc::channel();
        let (bg_reviewer_spawn_tx, bg_reviewer_spawn_rx) = mpsc::channel();
        let (bg_session_close_tx, bg_session_close_rx) = mpsc::channel();
        let (bg_inbox_read_tx, bg_inbox_read_rx) = mpsc::channel();
        let (bg_external_drain_tx, bg_external_drain_rx) = mpsc::channel();
        let (bg_external_inbox_tx, bg_external_inbox_rx) = mpsc::channel();
        Self {
            source_file: None,
            tasks: Vec::new(),
            project_tasks: BTreeMap::new(),
            dispatch_target: "agent".to_string(),
            new_task_input: TextEdit::new(""),
            board_sessions: Vec::new(),
            plan_wait_registrations: BTreeMap::new(),
            plan_wait_pending_evidence: Arc::new(Mutex::new(BTreeMap::new())),
            collab_grace_until: BTreeMap::new(),
            board_notes: Vec::new(),
            board_notes_store: None,
            loaded_note_projects: HashSet::new(),
            board_notes_load_errors: BTreeMap::new(),
            paused_collab_projects: HashSet::new(),
            peer_exchanges: VecDeque::new(),
            active_tab: None,
            note_filter: PlanNoteFilter::All,
            notes_composer_open: false,
            bg_notes_writer_tx: None,
            expanded_note_ids: HashSet::new(),
            expanded_session_file_ids: HashSet::new(),
            new_note_topic_input: TextEdit::new(""),
            new_note_kind: None,
            new_note_input: TextEdit::new(""),
            subagent_host: default_subagent_host(),
            project_claims: ProjectClaimsRegistry::default(),
            scheduler: ScheduleRunner::new(),
            workers: BTreeMap::new(),
            agent_leases: BTreeMap::new(),
            terminal_tool_outcomes: BTreeMap::new(),
            external_handoff_touched: BTreeMap::new(),
            external_handoff_bash_checks: BTreeMap::new(),
            terminal_round_sidecar_offset: BTreeMap::new(),
            terminal_last_review_sidecar_offset: BTreeMap::new(),
            recent_session_sends: VecDeque::new(),
            peer_hop_tracker: PeerHopTracker::default(),
            terminal_edit_seq: BTreeMap::new(),
            terminal_recent_edit_paths: BTreeMap::new(),
            pair_acked_edit_seq: BTreeMap::new(),
            external_inbox_on_disk: BTreeMap::new(),
            pending_inbox_writes: BTreeMap::new(),
            external_inbox_last_enqueued_at: BTreeMap::new(),
            external_deferred_settle_outcome: BTreeMap::new(),
            external_pending_delivery: BTreeMap::new(),
            external_drain_in_flight: HashSet::new(),
            external_pending_submits: BTreeMap::new(),
            bg_external_drain_tx,
            bg_external_drain_rx,
            bg_external_inbox_tx,
            bg_external_inbox_rx,
            #[cfg(test)]
            test_external_pty_writes: Vec::new(),
            delegated_usage_by_parent: std::collections::HashMap::new(),
            bg_session_send_tx,
            bg_session_send_rx,
            bg_reviewer_spawn_tx,
            bg_reviewer_spawn_rx,
            pending_reviewer_spawns: HashSet::new(),
            #[cfg(test)]
            test_reviewer_spawner: None,
            bg_session_close_tx,
            bg_session_close_rx,
            bg_inbox_read_tx,
            bg_inbox_read_rx,
            deferred_inbox_reads: Vec::new(),
            bg_claims_writer_tx: None,
            pending_approvals: Vec::new(),
            selected_approval_request_id: None,
            bg_approvals_rx: None,
            pending_async_subagent_wakeups: Vec::new(),
            next_worker_seq: 0,
            markers_swept: false,
            last_approval_poll: None,
            last_schedule_poll: None,
        }
    }
}

impl AppState {
    pub(crate) fn refresh_plan_board(&mut self) {
        let Some(root) = self.active_root() else {
            self.plan_board_ui.source_file = None;
            self.plan_board_ui.tasks.clear();
            return;
        };
        for rel in PLAN_CANDIDATE_FILES {
            if let Ok(content) = WorkspaceManager::read_text_file(&root, rel) {
                let mut parsed = parse_plan_tasks(&content, Some(&root));
                if parsed.is_empty() {
                    let wrapped = format!("## Plan\n{content}");
                    parsed = parse_plan_tasks(&wrapped, Some(&root));
                }
                if !parsed.is_empty() {
                    preserve_task_collab_metadata(&mut parsed, &self.plan_board_ui.tasks);
                    self.plan_board_ui.source_file = Some(rel.to_string());
                    self.plan_board_ui.tasks = parsed;
                    self.sync_plan_scheduler();
                    return;
                }
            }
        }
        self.plan_board_ui.source_file = None;
        self.plan_board_ui.tasks.clear();
        self.sync_plan_scheduler();
    }

    pub(crate) fn open_plan_board_panel(&mut self) {
        if self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        }
        self.set_right_pane(RightPane::PlanBoard);
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    #[cfg(test)]
    pub(crate) fn open_plan_board_on_tab(&mut self, tab: PlanBoardTab) {
        self.plan_board_ui.active_tab = Some(tab);
        self.open_plan_board_panel();
    }

    pub(crate) fn close_plan_board_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn project_root_for_key(&self, project_key: &str) -> Option<PathBuf> {
        if project_key == self.active_project_key() {
            return self.active_root();
        }
        self.workspace
            .projects()
            .iter()
            .find(|p| p.storage_key == project_key)
            .map(|p| p.root.clone())
    }

    pub(crate) fn ensure_plan_tasks_loaded_for_project(&mut self, project_key: &str) {
        if project_key == self.active_project_key() {
            if self.plan_board_ui.tasks.is_empty() {
                self.refresh_plan_board();
            }
            return;
        }
        if self
            .plan_board_ui
            .project_tasks
            .get(project_key)
            .is_some_and(|(_, t)| !t.is_empty())
        {
            return;
        }
        let Some(root) = self.project_root_for_key(project_key) else {
            return;
        };
        for rel in PLAN_CANDIDATE_FILES {
            if let Ok(content) = WorkspaceManager::read_text_file(&root, rel) {
                let mut parsed = parse_plan_tasks(&content, Some(&root));
                if parsed.is_empty() {
                    let wrapped = format!("## Plan\n{content}");
                    parsed = parse_plan_tasks(&wrapped, Some(&root));
                }
                if !parsed.is_empty() {
                    if let Some((_, existing)) = self.plan_board_ui.project_tasks.get(project_key) {
                        preserve_task_collab_metadata(&mut parsed, existing);
                    }
                    self.plan_board_ui
                        .project_tasks
                        .insert(project_key.to_string(), (Some(rel.to_string()), parsed));
                    return;
                }
            }
        }
    }

    pub(crate) fn tasks_for_project(&self, project_key: &str) -> &[PlanTask] {
        if project_key == self.active_project_key() {
            &self.plan_board_ui.tasks
        } else {
            self.plan_board_ui
                .project_tasks
                .get(project_key)
                .map(|(_, t)| t.as_slice())
                .unwrap_or(&[])
        }
    }

    pub(crate) fn tasks_for_project_mut(&mut self, project_key: &str) -> &mut Vec<PlanTask> {
        if project_key == self.active_project_key() {
            &mut self.plan_board_ui.tasks
        } else {
            &mut self
                .plan_board_ui
                .project_tasks
                .entry(project_key.to_string())
                .or_default()
                .1
        }
    }

    pub(crate) fn persist_plan_file(&mut self) {
        let active_key = self.active_project_key();
        self.persist_plan_file_for_project(&active_key, &[]);
    }

    pub(crate) fn persist_plan_file_with_removed(&mut self, removed_texts: &[&str]) {
        let active_key = self.active_project_key();
        self.persist_plan_file_for_project(&active_key, removed_texts);
    }

    pub(crate) fn persist_plan_file_for_project(
        &mut self,
        project_key: &str,
        removed_texts: &[&str],
    ) {
        let active_key = self.active_project_key();
        let src = if project_key == active_key {
            self.plan_board_ui.source_file.clone()
        } else {
            self.plan_board_ui
                .project_tasks
                .get(project_key)
                .and_then(|(s, _)| s.clone())
        };
        let Some(src) = src else {
            return;
        };
        if src.is_empty() || src.starts_with('/') {
            return;
        }
        let Some(root) = self.project_root_for_key(project_key) else {
            return;
        };
        let lease = match self.leases.acquire(&root, "plan-board") {
            Ok(l) => l,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
                return;
            }
        };
        let path = root.join(&src);
        let existing = std::fs::read_to_string(&path).unwrap_or_default();
        let tasks_snapshot = self.tasks_for_project(project_key).to_vec();
        let next = update_plan_markdown_preserving_prose(&existing, &tasks_snapshot, removed_texts);
        let write_res = selt_shared::durable_write::durable_atomic_write(&path, next.as_bytes());
        self.leases.release(&lease);
        if let Err(err) = write_res {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Failed to save {src}: {err}"),
            );
        }
    }

    pub(crate) fn cycle_plan_dispatch_target(&mut self) {
        let mut candidates = vec!["agent".to_string()];
        for opt in selt_runtime::terminal::external_cli_options() {
            if opt.resolved_path.is_some() {
                candidates.push(opt.id.to_string());
            }
        }
        let next_idx = candidates
            .iter()
            .position(|c| c == &self.plan_board_ui.dispatch_target)
            .map(|i| (i + 1) % candidates.len())
            .unwrap_or(0);
        self.plan_board_ui.dispatch_target = candidates[next_idx].clone();
    }

    pub(crate) fn add_plan_board_task(&mut self) {
        let raw = self.plan_board_ui.new_task_input.text.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let bullet = if raw.starts_with("- ") || raw.starts_with("* ") || raw.starts_with("+ ") {
            format!("## Plan\n{raw}")
        } else {
            format!("## Plan\n- {raw}")
        };
        let root = self.active_root();
        let parsed = parse_plan_tasks(&bullet, root.as_deref());
        if let Some(task) = parsed.into_iter().next() {
            self.plan_board_ui.tasks.push(task);
            self.sync_plan_scheduler();
            self.persist_plan_file();
            self.plan_board_ui.new_task_input = TextEdit::new("");
        } else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Task text is empty or exceeds the 500-character limit",
            );
        }
    }

    pub(crate) fn is_collab_paused(&self, project_key: &str) -> bool {
        self.plan_board_ui
            .paused_collab_projects
            .contains(project_key)
    }

    pub(crate) fn toggle_collab_paused_for_active_project(&mut self) {
        let proj = self.active_project_key();
        let now_paused = if self.plan_board_ui.paused_collab_projects.remove(&proj) {
            false
        } else {
            self.plan_board_ui
                .paused_collab_projects
                .insert(proj.clone());
            true
        };
        if let Some(srv) = &self.hook_server {
            srv.set_project_collab_paused(&proj, now_paused);
        }
        self.poll_external_inbox_delivery();
        if self.next_external_inbox_wake_delay().is_some()
            && let Some(wake) = &self.bg_wake
        {
            wake();
        }
    }

    pub(crate) fn record_peer_exchange(&mut self, event: PeerExchangeEvent) {
        while self.plan_board_ui.peer_exchanges.len() >= MAX_PEER_EXCHANGES {
            self.plan_board_ui.peer_exchanges.pop_front();
        }
        self.plan_board_ui.peer_exchanges.push_back(event);
    }

    pub(crate) fn remove_peer_exchange(&mut self, id: u64) {
        self.plan_board_ui.peer_exchanges.retain(|e| e.id != id);
    }

    pub(crate) fn clear_peer_exchanges_for_active_project(&mut self) {
        let proj = self.active_project_key();
        self.plan_board_ui
            .peer_exchanges
            .retain(|e| e.project_key != proj);
    }

    pub(crate) fn remove_session_peer_exchanges(&mut self, terminal_id: &str) {
        self.plan_board_ui.peer_exchanges.retain(|e| {
            e.from_terminal_id.as_deref() != Some(terminal_id) && e.to_terminal_id != terminal_id
        });
    }

    fn remove_board_notes_matching(
        &mut self,
        project_key: &str,
        pred: impl Fn(&BoardNote) -> bool,
    ) -> bool {
        if self
            .plan_board_ui
            .board_notes_load_errors
            .contains_key(project_key)
        {
            return false;
        }
        let removed_ids: Vec<String> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| n.project_key == project_key && pred(n))
            .map(|n| n.id.clone())
            .collect();
        if removed_ids.is_empty() {
            return false;
        }
        for id in &removed_ids {
            self.plan_board_ui.expanded_note_ids.remove(id);
        }
        self.plan_board_ui
            .board_notes
            .retain(|n| !removed_ids.contains(&n.id));
        self.persist_board_notes_for_project(project_key);
        true
    }

    pub(crate) fn remove_session_board_notes(
        &mut self,
        project_key: &str,
        terminal_id: &str,
        session_id: Option<&str>,
    ) {
        self.remove_board_notes_matching(project_key, |n| {
            n.author_terminal_id.as_deref() == Some(terminal_id)
                || session_id.is_some_and(|sid| n.author_session_id.as_deref() == Some(sid))
        });
    }

    pub(crate) fn clear_board_notes_for_active_project(&mut self) {
        let proj = self.active_project_key();
        if self
            .plan_board_ui
            .board_notes_load_errors
            .contains_key(&proj)
        {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Shared notes file could not be read; writes are paused to prevent data loss.",
            );
            return;
        }
        self.remove_board_notes_matching(&proj, |_| true);
    }

    fn release_worker_and_claims(
        &mut self,
        worker_id: Option<String>,
        claim: Option<(String, Vec<String>)>,
    ) {
        if let Some(wid) = worker_id {
            self.plan_board_ui.workers.remove(&wid);
        }
        if let Some((otid, paths)) = claim {
            let proj = self.active_project_key();
            let _ = self.release_project_claims_for_terminal(&proj, &otid, Some(&paths));
        }
    }

    fn finalize_removed_tasks(&mut self, removed: Vec<PlanTask>) {
        if removed.is_empty() {
            return;
        }
        let proj = self.active_project_key();
        let mut removed_texts = Vec::with_capacity(removed.len());
        let mut removed_ids = Vec::new();
        for mut task in removed {
            if let Some(id) = task.id.clone() {
                removed_ids.push(id);
            }
            let worker_id = task.worker_id.take();
            let claim = (!task.paths.is_empty())
                .then(|| {
                    task.owner_terminal_id
                        .as_ref()
                        .map(|otid| (otid.clone(), task.paths.clone()))
                })
                .flatten();
            task.claimed = None;
            self.release_worker_and_claims(worker_id, claim);
            removed_texts.push(task.text);
        }
        if !removed_ids.is_empty() {
            self.reconcile_plan_waiters_after_task_removal(&proj, &removed_ids);
        }
        let refs: Vec<&str> = removed_texts.iter().map(String::as_str).collect();
        self.sync_plan_scheduler();
        self.persist_plan_file_with_removed(&refs);
        self.sync_attention_and_notifications();
    }

    pub(crate) fn toggle_plan_task_done(&mut self, idx: usize) {
        let mut release_claim: Option<(String, Vec<String>)> = None;
        let mut released_worker: Option<String> = None;
        if let Some(task) = self.plan_board_ui.tasks.get_mut(idx) {
            let next_state = match task.state {
                PlanTaskState::Done => PlanTaskState::Pending,
                PlanTaskState::Pending | PlanTaskState::Active | PlanTaskState::Review => {
                    PlanTaskState::Done
                }
            };
            task.state = next_state;
            if next_state == PlanTaskState::Done {
                task.blocked_reason = None;
                if !task.paths.is_empty()
                    && let Some(ref otid) = task.owner_terminal_id
                {
                    release_claim = Some((otid.clone(), task.paths.clone()));
                }
            }
            released_worker = task.worker_id.take();
            task.claimed = None;
        }
        self.release_worker_and_claims(released_worker, release_claim);
        self.sync_plan_scheduler();
        self.persist_plan_file();
        self.sync_attention_and_notifications();
    }

    pub(crate) fn remove_plan_board_task(&mut self, idx: usize) {
        if idx >= self.plan_board_ui.tasks.len() {
            return;
        }
        let removed = self.plan_board_ui.tasks.remove(idx);
        self.finalize_removed_tasks(vec![removed]);
    }

    pub(crate) fn clear_done_plan_board_tasks(&mut self) {
        let mut kept = Vec::new();
        let mut removed = Vec::new();
        for task in self.plan_board_ui.tasks.drain(..) {
            if task.state == PlanTaskState::Done {
                removed.push(task);
            } else {
                kept.push(task);
            }
        }
        self.plan_board_ui.tasks = kept;
        self.finalize_removed_tasks(removed);
    }

    pub(crate) fn clear_all_plan_board_tasks(&mut self) {
        let removed = std::mem::take(&mut self.plan_board_ui.tasks);
        self.finalize_removed_tasks(removed);
    }

    pub(crate) fn dispatch_plan_task(&mut self, idx: usize) {
        self.dispatch_plan_task_by_index(idx);
    }

    pub(crate) fn mark_plan_progress_for_path(&mut self, rel_path: &str) {
        let active_key = self.active_project_key();
        self.mark_plan_progress_for_project(&active_key, rel_path);
    }

    pub(crate) fn mark_plan_progress_for_project(&mut self, project_key: &str, rel_path: &str) {
        let tasks = self.tasks_for_project_mut(project_key);
        if !tasks.is_empty() {
            let _ = mark_plan_progress(tasks, rel_path);
        }
    }

    fn ensure_notes_writer(&mut self) -> mpsc::Sender<(PathBuf, Vec<u8>)> {
        if let Some(ref tx) = self.plan_board_ui.bg_notes_writer_tx {
            return tx.clone();
        }
        let (tx, rx) = mpsc::channel::<(PathBuf, Vec<u8>)>();
        let _ = std::thread::Builder::new()
            .name("selt-board-notes-io".to_string())
            .spawn(move || {
                while let Ok((path, bytes)) = rx.recv() {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let _ = selt_shared::durable_write::durable_atomic_write(&path, &bytes);
                }
            });
        self.plan_board_ui.bg_notes_writer_tx = Some(tx.clone());
        tx
    }

    pub(crate) fn ensure_board_notes_loaded_for_project(&mut self, project_key: &str) {
        if self
            .plan_board_ui
            .loaded_note_projects
            .contains(project_key)
        {
            return;
        }
        self.plan_board_ui
            .loaded_note_projects
            .insert(project_key.to_string());
        let Some(store) = &self.plan_board_ui.board_notes_store else {
            return;
        };
        match store.load(project_key) {
            Ok(loaded) => {
                self.plan_board_ui
                    .board_notes_load_errors
                    .remove(project_key);
                for note in loaded {
                    if !self
                        .plan_board_ui
                        .board_notes
                        .iter()
                        .any(|existing| existing.id == note.id)
                    {
                        self.plan_board_ui.board_notes.push(note);
                    }
                }
            }
            Err(err) => {
                self.plan_board_ui
                    .board_notes_load_errors
                    .insert(project_key.to_string(), err);
            }
        }
    }

    pub(crate) fn persist_board_notes_for_project(&mut self, project_key: &str) {
        if self
            .plan_board_ui
            .board_notes_load_errors
            .contains_key(project_key)
        {
            return;
        }
        let Some(store) = &self.plan_board_ui.board_notes_store else {
            return;
        };
        let project_notes: Vec<BoardNote> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| n.project_key == project_key)
            .cloned()
            .collect();
        if self.bg_wake.is_some() {
            let Some(path) = store.notes_path(project_key) else {
                return;
            };
            let Ok(bytes) = serde_json::to_vec_pretty(&project_notes) else {
                return;
            };
            let tx = self.ensure_notes_writer();
            let _ = tx.send((path, bytes));
        } else {
            let _ = store.save(project_key, &project_notes);
        }
    }

    pub(crate) fn effective_board_sessions_for_project(
        &self,
        project_key: &str,
    ) -> Vec<BoardSessionEntry> {
        let mut out = Vec::new();
        for tab in &self.terminals.tabs {
            if tab.project_key != project_key
                || tab.exited_code.is_some()
                || self.worldlines.is_candidate_terminal(&tab.id)
            {
                continue;
            }
            let (messageable, tab_session_id) = match &tab.kind {
                TerminalTabKind::Agent { session_id, .. }
                | TerminalTabKind::ExternalCli { session_id, .. } => (
                    crate::session_messaging::tab_can_receive_inbox(tab),
                    session_id.clone(),
                ),
                TerminalTabKind::Shell { .. } => continue,
            };
            let meta = self
                .plan_board_ui
                .board_sessions
                .iter()
                .find(|s| s.project_key == project_key && s.terminal_id == tab.id);
            let status = if let Some(entry) = meta {
                entry.status
            } else if self.is_terminal_busy(&tab.id) {
                BoardSessionStatus::Working
            } else {
                BoardSessionStatus::Done
            };
            out.push(BoardSessionEntry {
                terminal_id: tab.id.clone(),
                project_key: tab.project_key.clone(),
                session_id: tab_session_id.or_else(|| meta.and_then(|m| m.session_id.clone())),
                title: tab.title.clone(),
                parent_terminal_id: meta
                    .and_then(|m| m.parent_terminal_id.clone())
                    .or_else(|| tab.handoff_parent.as_ref().map(|p| p.terminal_id.clone())),
                task_text: meta.and_then(|m| m.task_text.clone()),
                paths: meta.map(|m| m.paths.clone()).unwrap_or_default(),
                status,
                waiting_on_tasks: meta.map(|m| m.waiting_on_tasks.clone()).unwrap_or_default(),
                messageable,
            });
        }
        out
    }

    pub(crate) fn load_plan_tasks_for_project(&self, project_key: &str) -> Vec<PlanTask> {
        if project_key == self.active_project_key() {
            if !self.plan_board_ui.tasks.is_empty() {
                return self.plan_board_ui.tasks.clone();
            }
        } else if let Some((_, cached)) = self.plan_board_ui.project_tasks.get(project_key)
            && !cached.is_empty()
        {
            return cached.clone();
        }
        let Some(root) = self.project_root_for_key(project_key) else {
            return Vec::new();
        };
        for rel in PLAN_CANDIDATE_FILES {
            if let Ok(content) = WorkspaceManager::read_text_file(&root, rel) {
                let mut parsed = parse_plan_tasks(&content, Some(&root));
                if parsed.is_empty() {
                    let wrapped = format!("## Plan\n{content}");
                    parsed = parse_plan_tasks(&wrapped, Some(&root));
                }
                if !parsed.is_empty() {
                    return parsed;
                }
            }
        }
        Vec::new()
    }

    pub(crate) fn focus_terminal_tab_by_id(&mut self, terminal_id: &str) {
        let active_proj = self.active_project_key();
        let belongs_to_active = self
            .terminals
            .tabs
            .iter()
            .any(|t| t.id == terminal_id && t.project_key == active_proj);
        if belongs_to_active && self.terminals.activate_by_id(terminal_id) {
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
            self.pending_focus_terminal = true;
        }
    }

    pub(crate) fn arm_collab_grace(&mut self, project_key: &str) {
        if self.bg_wake.is_some() {
            const COLLAB_CLEANUP_GRACE: std::time::Duration = std::time::Duration::from_secs(3);
            self.plan_board_ui.collab_grace_until.insert(
                project_key.to_string(),
                Instant::now() + COLLAB_CLEANUP_GRACE,
            );
        }
    }

    pub(crate) fn next_collab_grace_delay(&self) -> Option<std::time::Duration> {
        let now = Instant::now();
        self.plan_board_ui
            .collab_grace_until
            .values()
            .map(|until| {
                until
                    .saturating_duration_since(now)
                    .max(std::time::Duration::from_millis(16))
            })
            .min()
    }

    pub(crate) fn project_has_active_collaboration(&self, project_key: &str) -> bool {
        if self
            .plan_board_ui
            .collab_grace_until
            .get(project_key)
            .is_some_and(|until| Instant::now() < *until)
        {
            return true;
        }
        if self.plan_board_ui.board_sessions.iter().any(|s| {
            s.project_key == project_key
                && matches!(
                    s.status,
                    BoardSessionStatus::Working | BoardSessionStatus::StandBy
                )
        }) {
            return true;
        }
        if self
            .tasks_for_project(project_key)
            .iter()
            .any(|t| matches!(t.state, PlanTaskState::Active | PlanTaskState::Review))
        {
            return true;
        }
        let events_dir = self.terminals.events_dir();
        for tab in &self.terminals.tabs {
            if tab.project_key != project_key
                || tab.exited_code.is_some()
                || self.worldlines.is_candidate_terminal(&tab.id)
            {
                continue;
            }
            if self.is_terminal_busy(&tab.id) {
                return true;
            }
            let worker_prefix = format!("{}:", tab.id);
            if self
                .plan_board_ui
                .workers
                .keys()
                .any(|wid| wid.starts_with(&worker_prefix))
            {
                return true;
            }
            if !self
                .plan_board_ui
                .subagent_host
                .active_runs_for(&tab.id)
                .is_empty()
            {
                return true;
            }
            if self
                .plan_board_ui
                .pending_approvals
                .iter()
                .any(|r| r.parent_terminal_id == tab.id)
            {
                return true;
            }
            if self
                .plan_board_ui
                .pending_async_subagent_wakeups
                .iter()
                .any(|(ptid, _, _)| ptid == &tab.id)
            {
                return true;
            }
            if tab
                .handoff_parent
                .as_ref()
                .is_some_and(|hp| hp.notify_on_settle)
                || tab.settle_waiters.iter().any(|w| w.notify_on_settle)
            {
                return true;
            }
            let has_pending = match &tab.kind {
                TerminalTabKind::Agent { .. } => events_dir.is_some_and(|dir| {
                    selt_shared::session_inbox::has_pending_session_inbox(dir, &tab.id)
                }),
                TerminalTabKind::ExternalCli { .. } => {
                    self.external_tab_has_pending_inbox_work(&tab.id)
                }
                TerminalTabKind::Shell { .. } => false,
            };
            if has_pending {
                return true;
            }
        }
        false
    }

    pub(crate) fn maybe_cleanup_finished_project_collaboration(
        &mut self,
        project_key: &str,
    ) -> bool {
        if self.project_has_active_collaboration(project_key) {
            return false;
        }
        self.plan_board_ui.collab_grace_until.remove(project_key);
        let mut changed = self.remove_board_notes_matching(project_key, |n| {
            n.author_terminal_id.is_some() || n.author_session_id.is_some()
        });

        let before_exchanges = self.plan_board_ui.peer_exchanges.len();
        self.plan_board_ui
            .peer_exchanges
            .retain(|e| e.project_key != project_key);
        if self.plan_board_ui.peer_exchanges.len() != before_exchanges {
            changed = true;
        }

        changed
    }

    pub(crate) fn can_clear_board_session(&self, entry: &BoardSessionEntry) -> bool {
        !matches!(
            entry.status,
            BoardSessionStatus::Working | BoardSessionStatus::StandBy
        ) && entry
            .parent_terminal_id
            .as_deref()
            .is_some_and(|pid| !pid.is_empty() && pid != entry.terminal_id)
            && !self.is_terminal_busy(&entry.terminal_id)
    }

    pub(crate) fn clear_finished_board_sessions(&mut self) {
        let proj = self.active_project_key();
        let mut finished_tids: Vec<String> = Vec::new();
        for s in self.effective_board_sessions_for_project(&proj) {
            if self.can_clear_board_session(&s) && !finished_tids.contains(&s.terminal_id) {
                finished_tids.push(s.terminal_id);
            }
        }
        for s in &self.plan_board_ui.board_sessions {
            if s.project_key == proj
                && self.can_clear_board_session(s)
                && !finished_tids.contains(&s.terminal_id)
            {
                finished_tids.push(s.terminal_id.clone());
            }
        }

        for tid in &finished_tids {
            if let Some(idx) = self
                .terminals
                .tabs
                .iter()
                .position(|t| t.id == *tid && t.project_key == proj)
                && !self.is_terminal_busy(tid)
            {
                self.close_terminal_tab_by_index(idx);
            }
        }

        self.plan_board_ui.board_sessions.retain(|s| {
            s.project_key != proj || !finished_tids.iter().any(|tid| tid == &s.terminal_id)
        });
    }

    pub(crate) fn remove_board_note(&mut self, note_id: &str) {
        let project_key = self
            .plan_board_ui
            .board_notes
            .iter()
            .find(|n| n.id == note_id)
            .map(|n| n.project_key.clone());
        if let Some(ref proj) = project_key
            && self
                .plan_board_ui
                .board_notes_load_errors
                .contains_key(proj)
        {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Shared notes file could not be read; writes are paused to prevent data loss.",
            );
            return;
        }
        self.plan_board_ui.board_notes.retain(|n| n.id != note_id);
        self.plan_board_ui.expanded_note_ids.remove(note_id);
        if let Some(proj) = project_key {
            self.persist_board_notes_for_project(&proj);
        }
    }

    pub(crate) fn submit_human_board_note(&mut self) {
        let topic_raw = self
            .plan_board_ui
            .new_note_topic_input
            .text
            .trim()
            .to_string();
        let body_raw = self.plan_board_ui.new_note_input.text.trim().to_string();
        if body_raw.is_empty() {
            return;
        }
        let (topic, body) = if !topic_raw.is_empty() {
            (Some(topic_raw.as_str()), body_raw.as_str())
        } else {
            parse_human_board_note_input(&body_raw)
        };
        let kind = self.plan_board_ui.new_note_kind;
        let proj = self.active_project_key();
        match self.post_plan_board_note_for_project(
            &proj,
            topic,
            body,
            kind,
            None,
            None,
            None,
            Some("You"),
            0,
            true,
            true,
        ) {
            Ok(_) => {
                self.plan_board_ui.new_note_topic_input = TextEdit::new("");
                self.plan_board_ui.new_note_input = TextEdit::new("");
                self.plan_board_ui.new_note_kind = None;
                self.plan_board_ui.notes_composer_open = false;
            }
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Warning, err.to_string());
            }
        }
    }
}

pub(crate) use crate::plan_board_view::plan_board_pane;
