//! Plan Board & Task Dispatch pane (`v0.1.80:electron/plan-board.ts`).
//!
//! Parses project plan tasks (`PLAN.md`, `TODO.md`, `.selt/plan.md`) via
//! `selt_runtime::plan_board::parse_plan_tasks`, tracks live file-edit progress
//! via `mark_plan_progress`, lets users add/toggle tasks, and dispatches tasks
//! directly to the active agent terminal. Zero FS I/O inside `view()`.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::Instant;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Align, Cursor, El, ScrollSpec, TextEdit, col, el, row, spacer, text, text_input};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::leases::WriteLeaseId;
use selt_runtime::plan_board::{
    BoardNote, BoardNotesStore, BoardSessionEntry, BoardSessionStatus, PlanTask, PlanTaskState,
    is_review_task, mark_plan_progress, parse_human_board_note_input, parse_plan_tasks,
    parse_schedule_marker, preserve_task_collab_metadata,
};
use selt_runtime::project_claims::ProjectClaimsRegistry;
use selt_runtime::scheduler::{ScheduleRunner, format_schedule_badge};
use selt_runtime::subagent_host::SubagentHost;
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::subagent_approval::SubagentApprovalRequest;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActivePane, AppState, RightPane};
use crate::plan_board_workers::{DispatchedWorker, default_subagent_host};
use crate::review_panel::{ButtonStyle, action_pill, action_pill_sized, panel_close_btn};
use crate::theme::SeltPalette;

const PLAN_CANDIDATE_FILES: [&str; 3] = ["PLAN.md", ".selt/plan.md", "TODO.md"];

fn update_plan_markdown_preserving_prose(existing: &str, tasks: &[PlanTask]) -> String {
    if existing.trim().is_empty() {
        let mut md = String::from("## Plan\n");
        for task in tasks {
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            md.push_str(&format!("- [{box_ch}] {}\n", task.text));
        }
        return md;
    }

    let mut matched = vec![false; tasks.len()];
    let mut lines: Vec<String> = existing.lines().map(ToString::to_string).collect();
    let mut last_task_line: Option<usize> = None;

    for (line_idx, line) in lines.iter_mut().enumerate() {
        let indent_len = line.len() - line.trim_start().len();
        let indent = &line[..indent_len];
        let trimmed = &line[indent_len..];
        let bullet_rest = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "));
        let Some(rest) = bullet_rest else {
            continue;
        };
        let body = rest
            .strip_prefix("[ ] ")
            .or_else(|| rest.strip_prefix("[x] "))
            .or_else(|| rest.strip_prefix("[X] "))
            .unwrap_or(rest)
            .trim();
        if let Some((tidx, task)) = tasks
            .iter()
            .enumerate()
            .find(|(i, t)| !matched[*i] && t.text.trim() == body)
        {
            matched[tidx] = true;
            last_task_line = Some(line_idx);
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            *line = format!("{indent}- [{box_ch}] {}", task.text);
        }
    }

    let mut new_lines: Vec<String> = Vec::new();
    for (i, task) in tasks.iter().enumerate() {
        if !matched[i] {
            let box_ch = if task.state == PlanTaskState::Done {
                "x"
            } else {
                " "
            };
            new_lines.push(format!("- [{box_ch}] {}", task.text));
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

    let mut out = lines.join("\n");
    out.push('\n');
    out
}

const MAX_PEER_EXCHANGES: usize = 30;
const MAX_PEER_SUMMARY_CHARS: usize = 80;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PeerExchangeEvent {
    pub(crate) project_key: String,
    pub(crate) from_terminal_id: Option<String>,
    pub(crate) from_title: String,
    pub(crate) to_terminal_id: String,
    pub(crate) to_title: String,
    pub(crate) summary: String,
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
            project_key,
            from_terminal_id,
            from_title,
            to_terminal_id,
            to_title,
            summary,
        }
    }
}

pub(crate) struct BgSessionSendOutcome {
    pub(crate) ok: bool,
    pub(crate) target_tid: String,
    pub(crate) dedupe_key: Option<(String, String, u64)>,
    pub(crate) rollback_waiter_tid: Option<String>,
    pub(crate) disarm_parent_tid: Option<String>,
    pub(crate) peer_exchange: Option<PeerExchangeEvent>,
}

pub(crate) struct BgSessionCloseCheck {
    pub(crate) target_tid: String,
    pub(crate) source_project: String,
    pub(crate) source_tid: Option<String>,
    pub(crate) source_sid: Option<String>,
    pub(crate) has_pending_inbox: bool,
    pub(crate) reply_tx: mpsc::Sender<CliControlResponse>,
}

pub(crate) struct PlanBoardUiState {
    pub(crate) source_file: Option<String>,
    pub(crate) tasks: Vec<PlanTask>,
    pub(crate) new_task_input: TextEdit,
    pub(crate) board_sessions: Vec<BoardSessionEntry>,
    pub(crate) dismissed_board_session_ids: HashSet<String>,
    pub(crate) collab_grace_until: BTreeMap<String, Instant>,
    pub(crate) board_notes: Vec<BoardNote>,
    pub(crate) board_notes_store: Option<BoardNotesStore>,
    pub(crate) loaded_note_projects: HashSet<String>,
    pub(crate) board_notes_load_errors: BTreeMap<String, String>,
    pub(crate) paused_collab_projects: HashSet<String>,
    pub(crate) peer_exchanges: VecDeque<PeerExchangeEvent>,
    pub(crate) notes_collapsed: bool,
    pub(crate) notes_composer_open: bool,
    pub(crate) bg_notes_writer_tx: Option<mpsc::Sender<(PathBuf, Vec<u8>)>>,
    pub(crate) expanded_note_ids: HashSet<String>,
    pub(crate) new_note_input: TextEdit,
    pub(crate) subagent_host: SubagentHost,
    pub(crate) project_claims: ProjectClaimsRegistry,
    pub(crate) scheduler: ScheduleRunner,
    pub(crate) workers: BTreeMap<String, DispatchedWorker>,
    pub(crate) agent_leases: BTreeMap<String, WriteLeaseId>,
    pub(crate) terminal_tool_outcomes: BTreeMap<String, BTreeMap<String, bool>>,
    pub(crate) recent_session_sends: VecDeque<(String, String, u64, Instant)>,
    pub(crate) bg_session_send_tx: mpsc::Sender<BgSessionSendOutcome>,
    pub(crate) bg_session_send_rx: mpsc::Receiver<BgSessionSendOutcome>,
    pub(crate) bg_session_close_tx: mpsc::Sender<BgSessionCloseCheck>,
    pub(crate) bg_session_close_rx: mpsc::Receiver<BgSessionCloseCheck>,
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
        let (bg_session_close_tx, bg_session_close_rx) = mpsc::channel();
        Self {
            source_file: None,
            tasks: Vec::new(),
            new_task_input: TextEdit::new(""),
            board_sessions: Vec::new(),
            dismissed_board_session_ids: HashSet::new(),
            collab_grace_until: BTreeMap::new(),
            board_notes: Vec::new(),
            board_notes_store: None,
            loaded_note_projects: HashSet::new(),
            board_notes_load_errors: BTreeMap::new(),
            paused_collab_projects: HashSet::new(),
            peer_exchanges: VecDeque::new(),
            notes_collapsed: false,
            notes_composer_open: false,
            bg_notes_writer_tx: None,
            expanded_note_ids: HashSet::new(),
            new_note_input: TextEdit::new(""),
            subagent_host: default_subagent_host(),
            project_claims: ProjectClaimsRegistry::default(),
            scheduler: ScheduleRunner::new(),
            workers: BTreeMap::new(),
            agent_leases: BTreeMap::new(),
            terminal_tool_outcomes: BTreeMap::new(),
            recent_session_sends: VecDeque::new(),
            bg_session_send_tx,
            bg_session_send_rx,
            bg_session_close_tx,
            bg_session_close_rx,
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

    pub(crate) fn close_plan_board_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn persist_plan_file(&mut self) {
        let Some(src) = self.plan_board_ui.source_file.clone() else {
            return;
        };
        if src.is_empty() || src.starts_with('/') {
            return;
        }
        let Some(root) = self.active_root() else {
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
        let next = update_plan_markdown_preserving_prose(&existing, &self.plan_board_ui.tasks);
        let write_res = selt_shared::durable_write::durable_atomic_write(&path, next.as_bytes());
        self.leases.release(&lease);
        if let Err(err) = write_res {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Failed to save {src}: {err}"),
            );
        }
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
        if !self.plan_board_ui.paused_collab_projects.remove(&proj) {
            self.plan_board_ui.paused_collab_projects.insert(proj);
            self.push_info_toast("Agent collaboration paused for this project");
        } else {
            self.push_info_toast("Agent collaboration resumed for this project");
        }
    }

    pub(crate) fn record_peer_exchange(&mut self, event: PeerExchangeEvent) {
        while self.plan_board_ui.peer_exchanges.len() >= MAX_PEER_EXCHANGES {
            self.plan_board_ui.peer_exchanges.pop_front();
        }
        self.plan_board_ui.peer_exchanges.push_back(event);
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
        let removed_ids: Vec<String> = self
            .plan_board_ui
            .board_notes
            .iter()
            .filter(|n| n.project_key == proj)
            .map(|n| n.id.clone())
            .collect();
        if removed_ids.is_empty() {
            return;
        }
        for id in &removed_ids {
            self.plan_board_ui.expanded_note_ids.remove(id);
        }
        self.plan_board_ui
            .board_notes
            .retain(|n| n.project_key != proj);
        self.persist_board_notes_for_project(&proj);
    }

    pub(crate) fn toggle_plan_task_done(&mut self, idx: usize) {
        let mut released_worker: Option<String> = None;
        let mut release_claim: Option<(String, Vec<String>)> = None;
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
            if let Some(wid) = task.worker_id.take() {
                released_worker = Some(wid);
            }
            task.claimed = None;
        }
        if let Some(wid) = released_worker {
            self.plan_board_ui.workers.remove(&wid);
        }
        if let Some((otid, paths)) = release_claim {
            let proj = self.active_project_key();
            let _ = self.release_project_claims_for_terminal(&proj, &otid, Some(&paths));
        }
        self.sync_plan_scheduler();
        self.persist_plan_file();
        self.sync_attention_and_notifications();
    }

    pub(crate) fn dispatch_plan_task(&mut self, idx: usize) {
        self.dispatch_plan_task_by_index(idx);
    }

    pub(crate) fn mark_plan_progress_for_path(&mut self, rel_path: &str) {
        if !self.plan_board_ui.tasks.is_empty() {
            let _ = mark_plan_progress(&mut self.plan_board_ui.tasks, rel_path);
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
            if tab.project_key != project_key || tab.exited_code.is_some() {
                continue;
            }
            let (messageable, tab_session_id) = match &tab.kind {
                TerminalTabKind::Agent { session_id, .. } => (true, session_id.clone()),
                TerminalTabKind::ExternalCli { session_id, .. } => (false, session_id.clone()),
                TerminalTabKind::Shell { .. } => continue,
            };
            let meta = self
                .plan_board_ui
                .board_sessions
                .iter()
                .find(|s| s.project_key == project_key && s.terminal_id == tab.id);
            let status = if let Some(entry) = meta {
                entry.status
            } else if self
                .terminals
                .activity
                .activity_for(&tab.id)
                .is_some_and(|a| {
                    a.run_active
                        || matches!(a.status, ActivityStatus::Working | ActivityStatus::Blocked)
                })
            {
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
                messageable,
            });
        }
        out
    }

    pub(crate) fn load_plan_tasks_for_project(&self, project_key: &str) -> Vec<PlanTask> {
        if project_key == self.active_project_key() && !self.plan_board_ui.tasks.is_empty() {
            return self.plan_board_ui.tasks.clone();
        }
        let Some(root) = self
            .workspace
            .projects()
            .iter()
            .find(|p| p.storage_key == project_key)
            .map(|p| p.root.clone())
        else {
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

    pub(crate) fn visible_plan_board_sessions_for_project(
        &self,
        project_key: &str,
    ) -> Vec<BoardSessionEntry> {
        let mut sessions = self.effective_board_sessions_for_project(project_key);
        sessions.retain(|s| {
            !self
                .plan_board_ui
                .dismissed_board_session_ids
                .contains(&s.terminal_id)
        });
        sessions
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
        if self
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.project_key == project_key && s.status == BoardSessionStatus::Working)
        {
            return true;
        }
        let events_dir = self.terminals.events_dir();
        for tab in &self.terminals.tabs {
            if tab.project_key != project_key || tab.exited_code.is_some() {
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
            if matches!(tab.kind, TerminalTabKind::Agent { .. })
                && events_dir.is_some_and(|dir| {
                    selt_shared::session_inbox::has_pending_session_inbox(dir, &tab.id)
                })
            {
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
        let mut changed = false;

        let prev_sess_len = self.plan_board_ui.board_sessions.len();
        self.plan_board_ui
            .board_sessions
            .retain(|s| s.project_key != project_key || s.status == BoardSessionStatus::Working);
        if self.plan_board_ui.board_sessions.len() != prev_sess_len {
            changed = true;
        }

        for tab in &self.terminals.tabs {
            if tab.project_key == project_key
                && tab.exited_code.is_none()
                && !matches!(tab.kind, TerminalTabKind::Shell { .. })
                && !self.is_terminal_busy(&tab.id)
                && self
                    .plan_board_ui
                    .dismissed_board_session_ids
                    .insert(tab.id.clone())
            {
                changed = true;
            }
        }

        if !self
            .plan_board_ui
            .board_notes_load_errors
            .contains_key(project_key)
        {
            let removed_ids: HashSet<String> = self
                .plan_board_ui
                .board_notes
                .iter()
                .filter(|n| {
                    n.project_key == project_key
                        && (n.author_terminal_id.is_some() || n.author_session_id.is_some())
                })
                .map(|n| n.id.clone())
                .collect();
            if !removed_ids.is_empty() {
                for id in &removed_ids {
                    self.plan_board_ui.expanded_note_ids.remove(id);
                }
                self.plan_board_ui
                    .board_notes
                    .retain(|n| !removed_ids.contains(&n.id));
                self.persist_board_notes_for_project(project_key);
                changed = true;
            }
        }

        changed
    }

    pub(crate) fn clear_finished_board_sessions(&mut self) {
        let proj = self.active_project_key();
        let visible = self.visible_plan_board_sessions_for_project(&proj);
        let finished_tids: Vec<String> = visible
            .into_iter()
            .filter(|s| s.status != BoardSessionStatus::Working)
            .map(|s| s.terminal_id)
            .collect();

        let mut closable_tids: Vec<String> = Vec::new();
        let mut skipped_tids: HashSet<String> = HashSet::new();
        for tid in &finished_tids {
            let Some(idx) = self.terminals.tabs.iter().position(|t| t.id == *tid) else {
                continue;
            };
            let tab = &self.terminals.tabs[idx];
            if tab.project_key != proj || matches!(tab.kind, TerminalTabKind::Shell { .. }) {
                continue;
            }
            if self.session_close_active_reason(idx).is_some() {
                skipped_tids.insert(tid.clone());
                continue;
            }
            if tab
                .handoff_parent
                .as_ref()
                .is_some_and(|hp| hp.notify_on_settle)
                || tab.settle_waiters.iter().any(|w| w.notify_on_settle)
            {
                skipped_tids.insert(tid.clone());
                continue;
            }
            if tab.exited_code.is_none()
                && matches!(tab.kind, TerminalTabKind::Agent { .. })
                && self.terminals.events_dir().is_some_and(|dir| {
                    selt_shared::session_inbox::has_pending_session_inbox(dir, &tab.id)
                })
            {
                skipped_tids.insert(tid.clone());
                continue;
            }
            closable_tids.push(tid.clone());
        }

        // Preserve any tab that is still the parent of another live tab not being closed.
        let closable_set: HashSet<String> = closable_tids.iter().cloned().collect();
        let active_parents: HashSet<String> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                t.project_key == proj && t.exited_code.is_none() && !closable_set.contains(&t.id)
            })
            .filter_map(|t| t.handoff_parent.as_ref().map(|hp| hp.terminal_id.clone()))
            .chain(
                self.plan_board_ui
                    .board_sessions
                    .iter()
                    .filter(|s| s.project_key == proj && !closable_set.contains(&s.terminal_id))
                    .filter_map(|s| s.parent_terminal_id.clone()),
            )
            .collect();
        closable_tids.retain(|tid| !active_parents.contains(tid));

        let total_proj_tabs = self
            .terminals
            .tabs
            .iter()
            .filter(|t| t.project_key == proj)
            .count();
        if closable_tids.len() >= total_proj_tabs && total_proj_tabs > 0 {
            let active_tid = self.terminals.active_tab().map(|t| t.id.as_str());
            let preserve_tid = closable_tids
                .iter()
                .find(|tid| {
                    active_tid == Some(tid.as_str())
                        && self
                            .terminals
                            .tabs
                            .iter()
                            .find(|t| t.id == **tid)
                            .is_some_and(|t| t.handoff_parent.is_none())
                })
                .or_else(|| {
                    closable_tids.iter().find(|tid| {
                        self.terminals
                            .tabs
                            .iter()
                            .find(|t| t.id == **tid)
                            .is_some_and(|t| t.handoff_parent.is_none())
                    })
                })
                .or_else(|| {
                    active_tid.and_then(|aid| closable_tids.iter().find(|tid| tid.as_str() == aid))
                })
                .or_else(|| closable_tids.first())
                .cloned();
            if let Some(keep) = preserve_tid {
                closable_tids.retain(|tid| tid != &keep);
            }
        }

        let mut closed_count = 0usize;
        for tid in closable_tids {
            if let Some(idx) = self.terminals.tabs.iter().position(|t| t.id == tid) {
                self.close_terminal_tab_by_index(idx);
                closed_count += 1;
            }
        }

        self.plan_board_ui.board_sessions.retain(|s| {
            s.project_key != proj
                || s.status == BoardSessionStatus::Working
                || skipped_tids.contains(&s.terminal_id)
        });

        for tid in finished_tids {
            if skipped_tids.contains(&tid) {
                continue;
            }
            if self
                .terminals
                .tabs
                .iter()
                .any(|t| t.id == tid && t.project_key == proj && t.exited_code.is_none())
                && !self.is_terminal_busy(&tid)
            {
                self.plan_board_ui.dismissed_board_session_ids.insert(tid);
            }
        }

        let skipped_busy = skipped_tids.len();
        if closed_count > 0 && skipped_busy > 0 {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                format!(
                    "Closed {closed_count} finished session(s); skipped {skipped_busy} with active work or unread messages"
                ),
            );
        } else if closed_count > 0 {
            self.push_info_toast(format!("Closed {closed_count} finished session(s)"));
        } else if skipped_busy > 0 {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                format!("Skipped {skipped_busy} session(s) with active work or unread messages"),
            );
        }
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
        let raw = self.plan_board_ui.new_note_input.text.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let (topic, body) = parse_human_board_note_input(&raw);
        let proj = self.active_project_key();
        match self.post_plan_board_note_for_project(
            &proj,
            topic,
            body,
            None,
            None,
            None,
            None,
            Some("You"),
            0,
            true,
            true,
        ) {
            Ok(_) => {
                self.plan_board_ui.new_note_input = TextEdit::new("");
            }
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Warning, err.to_string());
            }
        }
    }
}

pub(crate) fn plan_board_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let total = state.plan_board_ui.tasks.len();
    let done = state
        .plan_board_ui
        .tasks
        .iter()
        .filter(|t| t.state == PlanTaskState::Done)
        .count();
    let src_badge = state
        .plan_board_ui
        .source_file
        .as_deref()
        .unwrap_or("in-memory");

    let active_subs = state.plan_board_ui.subagent_host.active_count();
    let sched_count = state.plan_board_ui.scheduler.scheduled_count();
    let sched_label = if state.plan_board_ui.scheduler.enabled {
        format!("Schedules ({sched_count})")
    } else {
        format!("Schedules Paused ({sched_count})")
    };

    let mut header = row()
        .key("plan-board-header")
        .w_full()
        .h(38.0)
        .px(10.0)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(
            text(format!("Plan Board ({done}/{total})"))
                .font(TextStyle::new(12.5, 600.0))
                .color(p.text)
                .shrink_by(0.0),
        )
        .child(
            text(src_badge)
                .font(mono)
                .color(p.text_dim)
                .min_w(0.0)
                .truncate(),
        );
    if active_subs > 0 {
        header = header.child(
            text(format!("{active_subs} sub"))
                .font(mono)
                .color(p.accent)
                .shrink_by(0.0),
        );
    }
    header = header
        .child(spacer())
        .child(action_pill(
            "plan-dispatch-batch-btn",
            "Dispatch Batch",
            ButtonStyle::Primary,
            p,
            |s| s.dispatch_plan_batch(),
        ))
        .child(panel_close_btn(
            "plan-back",
            "Close Plan Board",
            p,
            |s, tx| {
                s.close_plan_board_panel();
                s.focus_terminal_if_visible(tx);
            },
        ));

    let sched_dot = if state.plan_board_ui.scheduler.enabled {
        p.green
    } else {
        p.yellow
    };
    let sched_toggle = row()
        .key("plan-schedules-toggle")
        .role("button")
        .label(sched_label.clone())
        .focusable(true)
        .h(24.0)
        .px(9.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(|s: &mut AppState| s.toggle_plan_scheduler())
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(sched_dot)
                .a11y_hidden(),
        )
        .child(
            text(sched_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        );

    let active_proj = state.active_project_key();
    let project_notes: Vec<&BoardNote> = state
        .plan_board_ui
        .board_notes
        .iter()
        .filter(|n| n.project_key == active_proj)
        .collect();
    let notes_load_error = state
        .plan_board_ui
        .board_notes_load_errors
        .get(&active_proj);
    let show_notes_section = !project_notes.is_empty()
        || notes_load_error.is_some()
        || state.plan_board_ui.notes_composer_open;
    let collab_paused = state.is_collab_paused(&active_proj);
    let collab_dot = if collab_paused { p.yellow } else { p.green };
    let collab_label = if collab_paused {
        "Collab Paused"
    } else {
        "Collab Active"
    };
    let collab_toggle = row()
        .key("plan-collab-toggle")
        .role("button")
        .label(collab_label)
        .focusable(true)
        .h(24.0)
        .px(9.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(p.bg_raised)
        .hover(p.bg_hover)
        .border(1.0, p.border)
        .on_press(|s: &mut AppState| s.toggle_collab_paused_for_active_project())
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(collab_dot)
                .a11y_hidden(),
        )
        .child(
            text(collab_label)
                .font(TextStyle::new(11.5, 500.0))
                .color(p.text_dim)
                .a11y_hidden(),
        );

    let mut actions_bar = row()
        .key("plan-board-actions-bar")
        .w_full()
        .h(34.0)
        .px(space::S2)
        .center_y()
        .gap(6.0)
        .fill(p.bg_panel)
        .child(sched_toggle)
        .child(collab_toggle)
        .child(spacer());
    if !show_notes_section {
        actions_bar = actions_bar.child(action_pill(
            "plan-notes-add-toggle",
            "Add Note",
            ButtonStyle::Ghost,
            p,
            |s| {
                s.plan_board_ui.notes_composer_open = true;
                s.plan_board_ui.notes_collapsed = false;
            },
        ));
    }
    actions_bar = actions_bar.child(action_pill(
        "plan-refresh-btn",
        "Reload",
        ButtonStyle::Ghost,
        p,
        |s| s.refresh_plan_board(),
    ));

    let add_row = row()
        .w_full()
        .center_y()
        .gap(6.0)
        .child(
            text_input(&state.plan_board_ui.new_task_input, mono)
                .key("plan-add-input")
                .label("Add plan task")
                .single_line()
                .align_y(Align::Center)
                .grow(1.0)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg_panel)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder(
                    "Add a task (mention files or @model provider/id)…",
                    p.text_dim,
                )
                .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_task_input)
                .on_submit(|s: &mut AppState, _| s.add_plan_board_task()),
        )
        .child(action_pill_sized(
            "plan-add-btn",
            "Add",
            28.0,
            ButtonStyle::Secondary,
            p,
            |s| {
                s.add_plan_board_task();
            },
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(space::S3)
        .gap(8.0)
        .scroll(ScrollSpec::default())
        .child(add_row);

    for (idx, req) in state.plan_board_ui.pending_approvals.iter().enumerate() {
        let req_id_approve = req.request_id.clone();
        let req_id_deny = req.request_id.clone();
        body = body.child(
            row()
                .key(format!("subagent-approval-{idx}"))
                .w_full()
                .padding(space::S2)
                .center_y()
                .gap(8.0)
                .radius(radius::MD)
                .fill(p.bg_raised)
                .border(1.0, p.yellow.alpha(0.45))
                .child(
                    text(format!("Subagent {} requests: {}", req.run_id, req.command))
                        .font(mono)
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(action_pill(
                    format!("subagent-approve-{idx}"),
                    "Approve",
                    ButtonStyle::Tinted(p.green),
                    p,
                    move |s| {
                        s.decide_subagent_approval_by_id(&req_id_approve, true);
                    },
                ))
                .child(action_pill(
                    format!("subagent-deny-{idx}"),
                    "Deny",
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| {
                        s.decide_subagent_approval_by_id(&req_id_deny, false);
                    },
                )),
        );
    }

    if state.plan_board_ui.tasks.is_empty() {
        body = body.child(
            text("No tasks found in PLAN.md / TODO.md. Add a task above to start tracking.")
                .font(type_::BODY)
                .color(p.text_dim)
                .w_full()
                .min_w(0.0)
                .wrap(),
        );
    } else {
        for (idx, task) in state.plan_board_ui.tasks.iter().enumerate() {
            let (glyph, col_state, box_fill, box_border) = match task.state {
                PlanTaskState::Pending => ("", p.text_dim, p.bg, p.border),
                PlanTaskState::Active => ("•", p.accent, p.accent.alpha(0.14), p.accent.alpha(0.5)),
                PlanTaskState::Review => ("◎", p.yellow, p.yellow.alpha(0.14), p.yellow.alpha(0.5)),
                PlanTaskState::Done => ("✓", p.green, p.green.alpha(0.14), p.green.alpha(0.45)),
            };
            let task_checkbox = el()
                .key(format!("plan-task-toggle-{idx}"))
                .role("button")
                .label(format!("Toggle task {}", idx + 1))
                .focusable(true)
                .size(20.0, 20.0)
                .shrink_by(0.0)
                .center()
                .radius(5.0)
                .cursor(Cursor::Pointer)
                .fill(box_fill)
                .hover(p.bg_hover)
                .border(1.0, box_border)
                .on_press(move |s: &mut AppState| s.toggle_plan_task_done(idx))
                .child(
                    text(glyph)
                        .font(TextStyle::new(11.0, 600.0))
                        .color(col_state)
                        .a11y_hidden(),
                );
            let mut meta_parts = Vec::new();
            if !task.paths.is_empty() {
                meta_parts.push(task.paths.join(", "));
            }
            if let Some(m) = &task.model {
                meta_parts.push(format!("@{m}"));
            }
            if is_review_task(task) {
                meta_parts.push("@review".to_string());
            }
            if let Some(sched) = parse_schedule_marker(&task.text) {
                meta_parts.push(format_schedule_badge(sched));
            }
            if let Some(wid) = &task.worker_id {
                meta_parts.push(format!("worker:{wid}"));
            }
            if let Some(res) = &task.dispatch_result {
                meta_parts.push(format!("last:{:?}", res.outcome));
            }

            let mut card = col()
                .key(format!("plan-task-{idx}"))
                .w_full()
                .min_w(0.0)
                .padding(space::S2)
                .gap(4.0)
                .radius(radius::MD)
                .fill(p.bg_panel)
                .border(
                    1.0,
                    match task.state {
                        PlanTaskState::Active => p.accent.alpha(0.55),
                        PlanTaskState::Review => p.yellow.alpha(0.55),
                        PlanTaskState::Pending | PlanTaskState::Done => p.border,
                    },
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(8.0)
                        .child(task_checkbox)
                        .child(
                            text(task.text.clone())
                                .font(type_::BODY)
                                .color(if task.state == PlanTaskState::Done {
                                    p.text_dim
                                } else {
                                    p.text
                                })
                                .grow(1.0)
                                .min_w(0.0)
                                .wrap_anywhere(),
                        )
                        .child(if task.state == PlanTaskState::Pending {
                            action_pill(
                                format!("plan-task-dispatch-{idx}"),
                                "Dispatch",
                                ButtonStyle::Secondary,
                                p,
                                move |s| s.dispatch_plan_task(idx),
                            )
                        } else {
                            let (label, label_color) = match task.state {
                                PlanTaskState::Active => ("Running", p.text_dim.alpha(0.6)),
                                PlanTaskState::Review => ("Review", p.yellow),
                                PlanTaskState::Done => ("Done", p.text_dim.alpha(0.6)),
                                PlanTaskState::Pending => ("Dispatch", p.text_dim.alpha(0.6)),
                            };
                            el().key(format!("plan-task-dispatch-{idx}"))
                                .role("button")
                                .label(label)
                                .h(24.0)
                                .px(9.0)
                                .w_fit()
                                .shrink_by(0.0)
                                .center()
                                .radius(6.0)
                                .fill(if task.state == PlanTaskState::Review {
                                    p.yellow.alpha(0.14)
                                } else {
                                    p.bg_raised.alpha(0.45)
                                })
                                .border(
                                    1.0,
                                    if task.state == PlanTaskState::Review {
                                        p.yellow.alpha(0.45)
                                    } else {
                                        p.border
                                    },
                                )
                                .child(
                                    text(label)
                                        .font(TextStyle::new(11.5, 500.0))
                                        .color(label_color)
                                        .a11y_hidden(),
                                )
                        }),
                );
            if task.owner_terminal_id.is_some() || task.reviewer_terminal_id.is_some() {
                let mut pills = row().w_full().min_w(0.0).center_y().gap(6.0);
                if let Some(ref otid) = task.owner_terminal_id {
                    let owner_title = state
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == *otid)
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| "Owner".to_string());
                    let otid_click = otid.clone();
                    pills = pills.child(
                        el().key(format!("plan-task-owner-{idx}"))
                            .role("button")
                            .label(format!("Focus task owner {owner_title}"))
                            .focusable(true)
                            .h(20.0)
                            .px(7.0)
                            .min_w(0.0)
                            .max_w(160.0)
                            .center()
                            .radius(4.0)
                            .cursor(Cursor::Pointer)
                            .fill(p.accent.alpha(0.14))
                            .hover(p.bg_hover)
                            .border(1.0, p.accent.alpha(0.35))
                            .on_press(move |s: &mut AppState| {
                                s.focus_terminal_tab_by_id(&otid_click);
                            })
                            .child(
                                text(owner_title)
                                    .font(TextStyle::new(10.5, 500.0))
                                    .color(p.accent)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            ),
                    );
                }
                if let Some(ref rtid) = task.reviewer_terminal_id {
                    let rev_title = state
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == *rtid)
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| "Reviewer".to_string());
                    let rtid_click = rtid.clone();
                    pills = pills.child(
                        el().key(format!("plan-task-reviewer-{idx}"))
                            .role("button")
                            .label(format!("Focus task reviewer {rev_title}"))
                            .focusable(true)
                            .h(20.0)
                            .px(7.0)
                            .min_w(0.0)
                            .max_w(180.0)
                            .center()
                            .radius(4.0)
                            .cursor(Cursor::Pointer)
                            .fill(p.yellow.alpha(0.14))
                            .hover(p.bg_hover)
                            .border(1.0, p.yellow.alpha(0.35))
                            .on_press(move |s: &mut AppState| {
                                s.focus_terminal_tab_by_id(&rtid_click);
                            })
                            .child(
                                text(format!("Review: {rev_title}"))
                                    .font(TextStyle::new(10.5, 500.0))
                                    .color(p.yellow)
                                    .min_w(0.0)
                                    .truncate()
                                    .a11y_hidden(),
                            ),
                    );
                }
                card = card.child(pills);
            }
            if let Some(ref reason) = task.blocked_reason
                && task.state != PlanTaskState::Done
            {
                card = card.child(
                    text(format!("Blocked: {reason}"))
                        .font(mono)
                        .color(p.yellow)
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere(),
                );
            }
            if !meta_parts.is_empty() {
                card = card.child(
                    text(meta_parts.join(" · "))
                        .font(mono)
                        .color(p.text_dim)
                        .truncate(),
                );
            }
            body = body.child(card);
        }
    }

    let project_sessions = state.visible_plan_board_sessions_for_project(&active_proj);

    if !project_sessions.is_empty() {
        let has_finished = project_sessions
            .iter()
            .any(|s| s.status != BoardSessionStatus::Working);
        let mut sessions_header = row()
            .key("plan-sessions-header")
            .w_full()
            .center_y()
            .gap(6.0)
            .child(
                text(format!("Sessions ({})", project_sessions.len()))
                    .font(TextStyle::new(11.5, 600.0))
                    .color(p.text_dim),
            )
            .child(spacer());
        if has_finished {
            sessions_header = sessions_header.child(action_pill(
                "plan-sessions-clear-done",
                "Clear done",
                ButtonStyle::Ghost,
                p,
                |s| s.clear_finished_board_sessions(),
            ));
        }
        body = body.child(sessions_header);

        for (idx, sess) in project_sessions.iter().enumerate() {
            let (dot_color, status_word) = match sess.status {
                BoardSessionStatus::Working => (p.accent, "Working"),
                BoardSessionStatus::Done => (p.green, "Done"),
                BoardSessionStatus::Failed => (p.red, "Failed"),
            };
            let tid_for_click = sess.terminal_id.clone();
            let mut header_row = row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .child(
                    el().size(7.0, 7.0)
                        .radius(3.5)
                        .shrink_by(0.0)
                        .fill(dot_color)
                        .a11y_hidden(),
                )
                .child(
                    text(sess.title.clone())
                        .font(TextStyle::new(12.0, 600.0))
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate()
                        .a11y_hidden(),
                )
                .child(
                    text(status_word)
                        .font(TextStyle::new(11.0, 500.0))
                        .color(dot_color)
                        .shrink_by(0.0)
                        .a11y_hidden(),
                );
            if !sess.messageable {
                header_row = header_row.child(
                    el().px(5.0)
                        .py(1.0)
                        .radius(4.0)
                        .shrink_by(0.0)
                        .fill(p.bg_raised)
                        .border(1.0, p.border)
                        .child(
                            text("CLI")
                                .font(TextStyle::new(10.0, 600.0).mono())
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                );
            }
            header_row = header_row.child(
                text(sess.terminal_id.clone())
                    .font(mono)
                    .color(p.text_dim)
                    .shrink_by(0.0)
                    .a11y_hidden(),
            );
            let mut card = col()
                .key(format!("plan-session-{idx}"))
                .role("button")
                .label(format!("Focus session {} ({status_word})", sess.title))
                .focusable(true)
                .w_full()
                .min_w(0.0)
                .padding(space::S2)
                .gap(3.0)
                .radius(radius::MD)
                .cursor(Cursor::Pointer)
                .fill(p.bg_panel)
                .hover(p.bg_hover)
                .border(1.0, p.border)
                .on_press(move |s: &mut AppState| s.focus_terminal_tab_by_id(&tid_for_click))
                .child(header_row);
            if let Some(task_text) = sess
                .task_text
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                card = card.child(
                    text(task_text.to_string())
                        .font(type_::BODY)
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                );
            }
            if !sess.paths.is_empty() {
                card = card.child(
                    text(sess.paths.join(", "))
                        .font(mono)
                        .color(p.text_dim)
                        .truncate()
                        .a11y_hidden(),
                );
            }
            body = body.child(card);
        }
    }

    let project_claims = state
        .plan_board_ui
        .project_claims
        .list_for_project(&active_proj);
    if !project_claims.is_empty() {
        body = body.child(
            row()
                .key("plan-claims-header")
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(6.0)
                .child(
                    text(format!("File Claims ({})", project_claims.len()))
                        .font(TextStyle::new(11.5, 600.0))
                        .color(p.text_dim),
                ),
        );
        for (idx, claim) in project_claims.iter().enumerate() {
            let proj_rel = claim.project_key.clone();
            let tid_rel = claim.owner_terminal_id.clone();
            let run_rel = claim.owner_run_id.clone();
            let owner_label = if let Some(ref rid) = claim.owner_run_id {
                format!("{} · {rid}", claim.owner_title)
            } else {
                claim.owner_title.clone()
            };
            let mut header_row = row().w_full().min_w(0.0).center_y().gap(6.0).child(
                text(owner_label)
                    .font(TextStyle::new(11.5, 600.0))
                    .color(p.accent)
                    .min_w(0.0)
                    .truncate(),
            );
            if claim.auto_acquired {
                header_row = header_row.child(
                    text("auto")
                        .font(TextStyle::new(10.0, 500.0).mono())
                        .color(p.text_dim)
                        .shrink_by(0.0),
                );
            }
            header_row = header_row.child(spacer()).child(
                el().key(format!("plan-claim-release-{idx}"))
                    .role("button")
                    .label("Release file claim")
                    .focusable(true)
                    .size(20.0, 20.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(5.0)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| {
                        s.release_project_claim_from_ui(&proj_rel, &tid_rel, run_rel.as_deref());
                    })
                    .child(
                        text("×")
                            .font(TextStyle::new(12.5, 500.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                    ),
            );
            body = body.child(
                col()
                    .key(format!("plan-claim-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .padding(space::S2)
                    .gap(3.0)
                    .radius(radius::MD)
                    .fill(p.bg_panel)
                    .border(1.0, p.border)
                    .child(header_row)
                    .child(
                        text(claim.paths.join(", "))
                            .font(mono)
                            .color(p.text_dim)
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere(),
                    ),
            );
        }
    }

    if show_notes_section {
        let chevron = if state.plan_board_ui.notes_collapsed {
            "▸"
        } else {
            "▾"
        };
        let mut notes_header = row()
            .key("plan-notes-header")
            .w_full()
            .center_y()
            .gap(6.0)
            .child(
                el().key("plan-notes-toggle")
                    .role("button")
                    .label("Toggle shared notes")
                    .focusable(true)
                    .cursor(Cursor::Pointer)
                    .on_press(|s: &mut AppState| {
                        s.plan_board_ui.notes_collapsed = !s.plan_board_ui.notes_collapsed;
                    })
                    .child(
                        text(format!("{chevron} Shared Notes ({})", project_notes.len()))
                            .font(TextStyle::new(11.5, 600.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                    ),
            )
            .child(spacer());
        if !project_notes.is_empty() {
            notes_header = notes_header.child(action_pill(
                "plan-notes-clear-all",
                "Clear",
                ButtonStyle::Ghost,
                p,
                |s| s.clear_board_notes_for_active_project(),
            ));
        }
        body = body.child(notes_header);

        if notes_load_error.is_some() {
            body = body.child(
                el().key("plan-notes-load-error")
                    .w_full()
                    .min_w(0.0)
                    .padding(space::S2)
                    .radius(radius::MD)
                    .fill(p.yellow.alpha(0.12))
                    .border(1.0, p.yellow.alpha(0.45))
                    .child(
                        text("Shared notes file could not be read; writes are paused to prevent data loss.")
                            .font(mono)
                            .color(p.yellow)
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere(),
                    ),
            );
        }

        if !state.plan_board_ui.notes_collapsed {
            let note_add_row = row()
                .w_full()
                .center_y()
                .gap(6.0)
                .child(
                    text_input(&state.plan_board_ui.new_note_input, mono)
                        .key("plan-note-input")
                        .label("Share note or contract")
                        .single_line()
                        .align_y(Align::Center)
                        .grow(1.0)
                        .min_w(0.0)
                        .h(28.0)
                        .px(8.0)
                        .radius(6.0)
                        .fill(p.bg_panel)
                        .border(1.0, p.border)
                        .color(p.text)
                        .placeholder("Share note or contract (topic: body)…", p.text_dim)
                        .on_edit(|s: &mut AppState| &mut s.plan_board_ui.new_note_input)
                        .on_submit(|s: &mut AppState, _| s.submit_human_board_note()),
                )
                .child(action_pill_sized(
                    "plan-note-post-btn",
                    "Post",
                    28.0,
                    ButtonStyle::Secondary,
                    p,
                    |s| s.submit_human_board_note(),
                ));
            body = body.child(note_add_row);

            for (idx, note) in project_notes.iter().enumerate() {
                let note_id_dismiss = note.id.clone();
                let note_body_copy = note.body.clone();
                let author = note
                    .author_title
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| {
                        note.author_terminal_id
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .or_else(|| {
                        note.author_session_id
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                    })
                    .unwrap_or("unknown");
                let cleaned_body: String = note
                    .body
                    .replace("\r\n", "\n")
                    .replace('\r', "\n")
                    .chars()
                    .map(|c| {
                        if c == '\n' || c == '\t' {
                            c
                        } else if c.is_control() {
                            ' '
                        } else {
                            c
                        }
                    })
                    .collect();
                let is_expanded = state.plan_board_ui.expanded_note_ids.contains(&note.id);
                let (preview, is_truncated) = if is_expanded {
                    (cleaned_body, false)
                } else {
                    let (line_count, limited_lines) = {
                        let lines: Vec<&str> = cleaned_body.lines().collect();
                        let count = lines.len();
                        let joined = if count > 4 {
                            Some(lines[..4].join("\n"))
                        } else {
                            None
                        };
                        (count, joined.unwrap_or(cleaned_body))
                    };
                    if limited_lines.chars().count() > 240 {
                        let mut truncated: String = limited_lines.chars().take(239).collect();
                        truncated.push('…');
                        (truncated, true)
                    } else if line_count > 4 {
                        let mut truncated = limited_lines;
                        truncated.push('…');
                        (truncated, true)
                    } else {
                        (limited_lines, false)
                    }
                };
                let note_id_toggle = note.id.clone();
                let mut body_el = col()
                    .key(format!("plan-note-body-{idx}"))
                    .w_full()
                    .min_w(0.0)
                    .child(
                        text(preview)
                            .key(format!("plan-note-body-text-{idx}"))
                            .font(type_::BODY)
                            .color(p.text)
                            .w_full()
                            .min_w(0.0)
                            .wrap_anywhere(),
                    );
                if is_truncated || is_expanded {
                    body_el = body_el
                        .role("button")
                        .label(if is_expanded {
                            "Collapse note"
                        } else {
                            "Expand note"
                        })
                        .focusable(true)
                        .cursor(Cursor::Pointer)
                        .on_press(move |s: &mut AppState| {
                            if !s.plan_board_ui.expanded_note_ids.remove(&note_id_toggle) {
                                s.plan_board_ui
                                    .expanded_note_ids
                                    .insert(note_id_toggle.clone());
                            }
                        });
                }
                let copy_btn = el()
                    .key(format!("plan-note-copy-{idx}"))
                    .role("button")
                    .label("Copy note")
                    .focusable(true)
                    .h(20.0)
                    .px(5.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(4.0)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState, tx: &mut rune::Tx| {
                        tx.copy(note_body_copy.clone());
                        s.push_success_toast("Note copied to clipboard");
                    })
                    .child(
                        text("Copy")
                            .font(TextStyle::new(10.5, 500.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                    );
                let dismiss_btn = el()
                    .key(format!("plan-note-dismiss-{idx}"))
                    .role("button")
                    .label("Dismiss note")
                    .focusable(true)
                    .size(20.0, 20.0)
                    .shrink_by(0.0)
                    .center()
                    .radius(5.0)
                    .cursor(Cursor::Pointer)
                    .hover(p.bg_hover)
                    .on_press(move |s: &mut AppState| s.remove_board_note(&note_id_dismiss))
                    .child(
                        text("×")
                            .font(TextStyle::new(12.5, 500.0))
                            .color(p.text_dim)
                            .a11y_hidden(),
                    );
                let mut note_header = row().w_full().min_w(0.0).center_y().gap(6.0).child(
                    text(note.topic.clone())
                        .font(TextStyle::new(11.5, 600.0).mono())
                        .color(p.accent)
                        .min_w(0.0)
                        .truncate(),
                );
                if let Some(kind) = note.kind {
                    note_header = note_header.child(
                        el().px(4.0)
                            .py(1.0)
                            .radius(4.0)
                            .shrink_by(0.0)
                            .fill(p.bg_raised)
                            .border(1.0, p.border)
                            .child(
                                text(kind.as_str())
                                    .font(TextStyle::new(9.5, 500.0).mono())
                                    .color(p.text_dim),
                            ),
                    );
                }
                if note.revision > 1 {
                    note_header = note_header.child(
                        text(format!("v{}", note.revision))
                            .font(TextStyle::new(10.0, 400.0).mono())
                            .color(p.text_dim)
                            .shrink_by(0.0),
                    );
                }
                note_header = note_header
                    .child(
                        text(author.to_string())
                            .font(mono)
                            .color(p.text_dim)
                            .min_w(0.0)
                            .truncate(),
                    )
                    .child(spacer())
                    .child(copy_btn)
                    .child(dismiss_btn);
                body = body.child(
                    col()
                        .key(format!("plan-note-{idx}"))
                        .w_full()
                        .min_w(0.0)
                        .padding(space::S2)
                        .gap(3.0)
                        .radius(radius::MD)
                        .fill(p.bg_panel)
                        .border(1.0, p.border)
                        .child(note_header)
                        .child(body_el),
                );
            }
        }
    }

    col()
        .key("plan-board-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(actions_bar)
        .child(el().w_full().h(1.0).fill(p.border))
        .child(body)
}
