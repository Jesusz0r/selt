//! Interactive keyboard-navigable subagent, background command & child CLI inspector for `selt-agent` TUI.
//!
//! Modeled after Codex (`/subagents`), Claude Code (`/tasks` + `Ctrl+O` + `Down`), and
//! OpenCode (`Left`/`Right` sibling cycling, `Esc` back/exit):
//! - List mode: `Up`/`Down` (or `j`/`k`) selects a subagent, background command, or child CLI;
//!   `Enter` inspects it; `x` stops an active subagent or background command; `Esc` exits.
//! - Detail mode: `Up`/`Down`/`PgUp`/`PgDn`/`g`/`G` scrolls live trace/log/transcript,
//!   `f` toggles follow-tail, `Left`/`Right` (`[`/`]`) switches siblings, `x` stops active runs,
//!   `Esc` returns to the list (`Esc` again exits to main TUI).

use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::Path;

use selt_shared::bg_jobs::{
    BgJobDetail, BgJobStatus, BgJobSummary, bg_job_number, list_bg_jobs, load_bg_job_detail,
    request_bg_job_stop,
};
use selt_shared::subagent_inspector::{
    SubagentInspectDetail, SubagentInspectStatus, SubagentInspectSummary, SubagentTraceKind,
    list_subagent_runs, load_subagent_detail,
};
use selt_shared::subagent_wire::write_subagent_cancel_marker;
use selt_shared::usage::UsageTotals;

use crate::tui::state::{TuiAction, TuiApp};
use crate::tui::term::TuiKey;
use crate::tui::text::{
    sanitize_terminal_text, truncate_ansi_line, visible_width, wrap_plain_cols,
};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";
const AMBER_BOLD: &str = "\x1b[1;33m";
const BLUE_BOLD: &str = "\x1b[1;34m";
const SELECT_HL: &str = "\x1b[7;34m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildCliSummary {
    pub terminal_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub status: Option<String>,
    pub busy: bool,
    pub exited: bool,
    pub is_direct_child: bool,
    pub waiting_on_tasks: Vec<String>,
    pub blocked_reason: Option<String>,
    pub review_tasks: Vec<String>,
    pub active_subagent_ids: Vec<String>,
    pub active_bg_jobs: usize,
}

impl ChildCliSummary {
    pub fn canonical_status(&self) -> &str {
        if let Some(ref s) = self.status
            && !s.trim().is_empty()
        {
            return s.as_str();
        }
        if self.exited {
            "exited"
        } else if self.blocked_reason.is_some() {
            "blocked"
        } else if !self.waiting_on_tasks.is_empty() {
            "standby"
        } else if self.busy {
            "working"
        } else {
            "idle"
        }
    }

    pub fn is_active(&self) -> bool {
        !self.exited && (self.busy || self.canonical_status() == "working")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectableAgent {
    Subagent(SubagentInspectSummary),
    BgJob {
        summary: BgJobSummary,
        local_only: bool,
    },
    ChildSession(ChildCliSummary),
}

impl InspectableAgent {
    pub fn key(&self) -> String {
        match self {
            Self::Subagent(s) => format!("sub:{}:{}", s.parent_terminal_id, s.run_id),
            Self::BgJob { summary, .. } => {
                format!(
                    "bg:{}:{}",
                    summary.manifest.terminal_id, summary.manifest.job_id
                )
            }
            Self::ChildSession(c) => format!("cli:{}", c.terminal_id),
        }
    }

    pub fn is_active(&self) -> bool {
        match self {
            Self::Subagent(s) => s.status.is_active(),
            Self::BgJob { summary, .. } => summary.manifest.status.is_active(),
            Self::ChildSession(c) => c.is_active(),
        }
    }

    pub fn is_stoppable(&self) -> bool {
        match self {
            Self::Subagent(s) => s.status.is_active(),
            Self::BgJob { summary, .. } => summary.manifest.status.is_active(),
            Self::ChildSession(_) => false,
        }
    }

    pub fn detail_target(&self) -> InspectorDetailTarget {
        match self {
            Self::Subagent(s) => InspectorDetailTarget::Subagent {
                parent_tid: s.parent_terminal_id.clone(),
                run_id: s.run_id.clone(),
                created_at: s.created_at,
            },
            Self::BgJob {
                summary,
                local_only,
            } => InspectorDetailTarget::BgJob {
                terminal_id: summary.manifest.terminal_id.clone(),
                job_id: summary.manifest.job_id.clone(),
                local_only: *local_only,
            },
            Self::ChildSession(c) => InspectorDetailTarget::ChildSession {
                terminal_id: c.terminal_id.clone(),
                session_id: c.session_id.clone(),
            },
        }
    }
}

/// Identity-only target for inspector Detail loads and Stop actions so live status,
/// title, or model changes never invalidate an in-flight detail response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorDetailTarget {
    Subagent {
        parent_tid: String,
        run_id: String,
        created_at: u64,
    },
    BgJob {
        terminal_id: String,
        job_id: String,
        local_only: bool,
    },
    ChildSession {
        terminal_id: String,
        session_id: Option<String>,
    },
}

impl InspectorDetailTarget {
    pub fn key(&self) -> String {
        match self {
            Self::Subagent {
                parent_tid, run_id, ..
            } => format!("sub:{parent_tid}:{run_id}"),
            Self::BgJob {
                terminal_id,
                job_id,
                ..
            } => format!("bg:{terminal_id}:{job_id}"),
            Self::ChildSession { terminal_id, .. } => format!("cli:{terminal_id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorDetailData {
    Subagent(Box<SubagentInspectDetail>),
    BgJob(Box<BgJobDetail>),
    ChildSession { transcript: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorMode {
    List,
    Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInspectorState {
    pub mode: InspectorMode,
    pub items: Vec<InspectableAgent>,
    pub selected: usize,
    pub list_loading: bool,
    pub detail_target: Option<InspectorDetailTarget>,
    pub detail_child_snapshot: Option<ChildCliSummary>,
    pub detail: Option<InspectorDetailData>,
    pub detail_loading: bool,
    pub detail_error: Option<String>,
    pub detail_scroll: Cell<usize>,
    pub detail_max_scroll: Cell<usize>,
    pub detail_follow: Cell<bool>,
    pub saved_composer: String,
    pub saved_cursor: usize,
}

impl SubagentInspectorState {
    pub fn open_new(saved_composer: String, saved_cursor: usize) -> Self {
        Self {
            mode: InspectorMode::List,
            items: Vec::new(),
            selected: 0,
            list_loading: true,
            detail_target: None,
            detail_child_snapshot: None,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_scroll: Cell::new(0),
            detail_max_scroll: Cell::new(0),
            detail_follow: Cell::new(true),
            saved_composer,
            saved_cursor,
        }
    }

    pub fn apply_list(&mut self, items: Vec<InspectableAgent>) {
        // In Detail mode, keep `selected` anchored to the viewed `detail_target` rather than
        // drifting if items reorder or insert; in List mode, keep it on the previously selected item.
        let anchor_key = if self.mode == InspectorMode::Detail {
            self.detail_target
                .as_ref()
                .map(InspectorDetailTarget::key)
                .or_else(|| self.items.get(self.selected).map(InspectableAgent::key))
        } else {
            self.items.get(self.selected).map(InspectableAgent::key)
        };
        self.items = items;
        self.list_loading = false;
        if let Some(key) = anchor_key {
            if let Some(pos) = self.items.iter().position(|it| it.key() == key) {
                self.selected = pos;
                if self.mode == InspectorMode::Detail {
                    if let Some(InspectableAgent::ChildSession(c)) = self.items.get(pos) {
                        self.detail_child_snapshot = Some(c.clone());
                    }
                    if let Some(item) = self.items.get(pos) {
                        self.detail_target = Some(item.detail_target());
                    }
                }
            } else if self.items.is_empty() {
                self.selected = 0;
            } else {
                self.selected = self.selected.min(self.items.len() - 1);
            }
        } else if self.items.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
        }
    }

    pub fn apply_detail(
        &mut self,
        target: &InspectorDetailTarget,
        res: Result<InspectorDetailData, String>,
    ) {
        if self.detail_target.as_ref().map(InspectorDetailTarget::key) != Some(target.key()) {
            return;
        }
        self.detail_loading = false;
        match res {
            Ok(data) => {
                // Keep matching list entry's live summary in sync immediately.
                match &data {
                    InspectorDetailData::Subagent(d) => {
                        let key = target.key();
                        if let Some(InspectableAgent::Subagent(s)) =
                            self.items.iter_mut().find(|it| it.key() == key)
                        {
                            *s = d.summary.clone();
                        }
                    }
                    InspectorDetailData::BgJob(d) => {
                        let key = target.key();
                        if let Some(InspectableAgent::BgJob { summary, .. }) =
                            self.items.iter_mut().find(|it| it.key() == key)
                        {
                            *summary = d.summary.clone();
                        }
                    }
                    InspectorDetailData::ChildSession { .. } => {}
                }
                self.detail = Some(data);
                self.detail_error = None;
            }
            Err(err) => {
                self.detail_error = Some(err);
            }
        }
    }

    pub fn selected_item(&self) -> Option<&InspectableAgent> {
        self.items.get(self.selected)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
    }

    pub fn move_selection_clamped(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        let next = if delta < 0 {
            self.selected.saturating_sub(delta.unsigned_abs())
        } else {
            self.selected.saturating_add(delta as usize).min(len - 1)
        };
        self.selected = next;
    }

    pub fn enter_selected(&mut self) -> Option<InspectorDetailTarget> {
        let item = self.selected_item()?;
        let target = item.detail_target();
        let child_snap = match item {
            InspectableAgent::ChildSession(c) => Some(c.clone()),
            _ => None,
        };
        self.mode = InspectorMode::Detail;
        self.detail_target = Some(target.clone());
        self.detail_child_snapshot = child_snap;
        self.detail = None;
        self.detail_loading = true;
        self.detail_error = None;
        self.detail_scroll.set(0);
        self.detail_max_scroll.set(0);
        self.detail_follow.set(true);
        Some(target)
    }

    pub fn detail_is_stoppable(&self) -> bool {
        let Some(ref target) = self.detail_target else {
            return false;
        };
        match (&self.detail, target) {
            (Some(InspectorDetailData::Subagent(d)), InspectorDetailTarget::Subagent { .. }) => {
                d.summary.status.is_active()
            }
            (Some(InspectorDetailData::BgJob(d)), InspectorDetailTarget::BgJob { .. }) => {
                d.summary.manifest.status.is_active()
            }
            (_, InspectorDetailTarget::ChildSession { .. }) => false,
            _ => {
                let key = target.key();
                self.items
                    .iter()
                    .find(|it| it.key() == key)
                    .is_some_and(InspectableAgent::is_stoppable)
            }
        }
    }

    pub fn scroll_detail_by(&self, delta: isize) {
        let max = self.detail_max_scroll.get();
        let cur = if self.detail_follow.get() {
            max
        } else {
            self.detail_scroll.get().min(max)
        };
        let next = if delta < 0 {
            cur.saturating_sub(delta.unsigned_abs())
        } else {
            cur.saturating_add(delta as usize).min(max)
        };
        self.detail_scroll.set(next);
        if delta < 0 {
            self.detail_follow.set(false);
        } else if delta > 0 && next >= max {
            self.detail_follow.set(true);
        }
    }

    pub fn detail_item_index(&self) -> Option<usize> {
        let key = self.detail_target.as_ref()?.key();
        self.items.iter().position(|it| it.key() == key)
    }
}

fn json_string_vec(entry: &serde_json::Value, key: &str) -> Vec<String> {
    entry
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// Parse live session JSON objects returned by `session_list_live` into `ChildCliSummary` entries.
/// Filters out `isSelf`, `parent_tid`, and plain `shell` tabs.
pub(crate) fn parse_live_child_sessions(
    live_sessions: &[serde_json::Value],
    parent_tid: Option<&str>,
) -> Vec<ChildCliSummary> {
    let mut child_sessions = Vec::new();
    for entry in live_sessions {
        if entry
            .get("isSelf")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        if entry
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|k| k.eq_ignore_ascii_case("shell"))
        {
            continue;
        }
        let Some(tid) = entry
            .get("terminalId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if parent_tid == Some(tid) {
            continue;
        }
        let handoff_parent = entry
            .get("parentTerminalId")
            .or_else(|| entry.get("handoffParentTerminalId"))
            .and_then(serde_json::Value::as_str);
        let is_direct_child = parent_tid.is_some() && handoff_parent == parent_tid;
        let title = entry
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Session")
            .to_string();
        let cli = entry
            .get("cli")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let model = entry
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let status = entry
            .get("status")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let session_id = entry
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let busy = entry
            .get("busy")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let exited = entry
            .get("exited")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let waiting_on_tasks = json_string_vec(entry, "waitingOnTasks");
        let blocked_reason = entry
            .get("blockedReason")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let review_tasks = json_string_vec(entry, "reviewTasks");
        let active_subagent_ids = json_string_vec(entry, "activeSubagentIds");
        let active_bg_jobs = entry
            .get("activeBgJobs")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0) as usize;
        child_sessions.push(ChildCliSummary {
            terminal_id: tid.to_string(),
            session_id,
            title,
            cli,
            model,
            status,
            busy,
            exited,
            is_direct_child,
            waiting_on_tasks,
            blocked_reason,
            review_tasks,
            active_subagent_ids,
            active_bg_jobs,
        });
    }
    child_sessions.sort_by(|a, b| {
        b.is_direct_child
            .cmp(&a.is_direct_child)
            .then_with(|| b.is_active().cmp(&a.is_active()))
            .then_with(|| (!b.review_tasks.is_empty()).cmp(&(!a.review_tasks.is_empty())))
            .then_with(|| a.title.cmp(&b.title))
    });
    child_sessions
}

/// Synchronously gather background subagents, background bash commands, and live
/// delegated child/peer CLI sessions (run on background worker thread).
pub fn load_inspector_list_sync(
    events_dir: Option<&Path>,
    parent_tid: Option<&str>,
) -> Vec<InspectableAgent> {
    let mut items = Vec::new();
    if let Some(dir) = events_dir {
        for sub in list_subagent_runs(dir, parent_tid) {
            items.push(InspectableAgent::Subagent(sub));
        }
    }

    // Background bash commands: merge persisted events_dir jobs (including subagents' jobs)
    // with in-process local jobs (so standalone TUI without `SELT_EVENTS_DIR` works too).
    let mut bg_seen: BTreeSet<(String, String)> = BTreeSet::new();
    let mut bg_entries: Vec<(BgJobSummary, bool)> = Vec::new();
    if let Some(dir) = events_dir {
        for job in list_bg_jobs(dir, parent_tid) {
            bg_seen.insert((
                job.manifest.terminal_id.clone(),
                job.manifest.job_id.clone(),
            ));
            bg_entries.push((job, false));
        }
    }
    for local_job in crate::tools::bash::list_local_bg_jobs() {
        let key = (
            local_job.manifest.terminal_id.clone(),
            local_job.manifest.job_id.clone(),
        );
        if bg_seen.insert(key) {
            bg_entries.push((local_job, true));
        }
    }
    bg_entries.sort_by(|a, b| {
        b.0.manifest
            .status
            .is_active()
            .cmp(&a.0.manifest.status.is_active())
            .then_with(|| b.0.manifest.started_at.cmp(&a.0.manifest.started_at))
            .then_with(|| {
                bg_job_number(&b.0.manifest.job_id).cmp(&bg_job_number(&a.0.manifest.job_id))
            })
            .then_with(|| a.0.manifest.terminal_id.cmp(&b.0.manifest.terminal_id))
    });
    for (summary, local_only) in bg_entries {
        items.push(InspectableAgent::BgJob {
            summary,
            local_only,
        });
    }

    let live_sessions = crate::tools::sessions::fetch_live_sessions_from_env();
    for sess in parse_live_child_sessions(&live_sessions, parent_tid) {
        items.push(InspectableAgent::ChildSession(sess));
    }
    items
}

/// Synchronously load full detail for one selected subagent, background command, or child CLI session.
pub fn load_inspector_detail_sync(
    events_dir: Option<&Path>,
    target: &InspectorDetailTarget,
) -> Result<InspectorDetailData, String> {
    match target {
        InspectorDetailTarget::Subagent {
            parent_tid, run_id, ..
        } => {
            let dir =
                events_dir.ok_or_else(|| "subagent events directory unavailable".to_string())?;
            let detail = load_subagent_detail(dir, parent_tid, run_id)?;
            Ok(InspectorDetailData::Subagent(Box::new(detail)))
        }
        InspectorDetailTarget::BgJob {
            terminal_id,
            job_id,
            local_only,
        } => {
            if !local_only && let Some(dir) = events_dir {
                match load_bg_job_detail(dir, terminal_id, job_id) {
                    Ok(detail) => return Ok(InspectorDetailData::BgJob(Box::new(detail))),
                    Err(err) => {
                        if let Ok(local) = crate::tools::bash::load_local_bg_job_detail(job_id)
                            && local.summary.manifest.terminal_id == *terminal_id
                        {
                            return Ok(InspectorDetailData::BgJob(Box::new(local)));
                        }
                        return Err(err);
                    }
                }
            }
            let detail = crate::tools::bash::load_local_bg_job_detail(job_id)?;
            if !local_only && detail.summary.manifest.terminal_id != *terminal_id {
                return Err(format!(
                    "background command '{job_id}' is no longer available for {terminal_id}"
                ));
            }
            Ok(InspectorDetailData::BgJob(Box::new(detail)))
        }
        InspectorDetailTarget::ChildSession {
            terminal_id,
            session_id,
        } => {
            // Host `session_read` enforces mutual exclusivity between `targetTerminalId`
            // and `targetSessionId`: pass `terminal_id` when present, falling back to `session_id`.
            let (req_tid, req_sid) = if !terminal_id.trim().is_empty() {
                (Some(terminal_id.as_str()), None)
            } else {
                (None, session_id.as_deref())
            };
            let transcript = crate::tools::sessions::read_live_session_from_env(req_tid, req_sid)?;
            Ok(InspectorDetailData::ChildSession { transcript })
        }
    }
}

/// Execute a stop/cancel request for subagent cancel markers or background command jobs.
pub fn stop_inspectable_sync(events_dir: Option<&Path>, target: &InspectorDetailTarget) -> bool {
    match target {
        InspectorDetailTarget::Subagent {
            parent_tid,
            run_id,
            created_at,
        } => events_dir
            .is_some_and(|dir| write_subagent_cancel_marker(dir, parent_tid, run_id, *created_at)),
        InspectorDetailTarget::BgJob {
            terminal_id,
            job_id,
            local_only,
        } => {
            let matches_local = *local_only
                || crate::tools::bash::load_local_bg_job_detail(job_id)
                    .is_ok_and(|d| d.summary.manifest.terminal_id == *terminal_id);
            if matches_local && crate::tools::bash::stop_background_bash_job(job_id) {
                return true;
            }
            if !local_only && let Some(dir) = events_dir {
                return request_bg_job_stop(dir, terminal_id, job_id);
            }
            false
        }
        InspectorDetailTarget::ChildSession { .. } => false,
    }
}

pub fn close_subagent_inspector(app: &mut TuiApp) {
    if let Some(insp) = app.subagent_inspector.take() {
        app.composer = insp.saved_composer;
        app.cursor_chars = insp.saved_cursor.min(app.composer.chars().count());
    }
}

pub fn handle_subagent_inspector_key(app: &mut TuiApp, key: TuiKey) -> TuiAction {
    let Some(insp) = app.subagent_inspector.as_mut() else {
        return TuiAction::None;
    };
    match insp.mode {
        InspectorMode::List => match key {
            TuiKey::Up | TuiKey::Char('k') => {
                insp.move_selection(-1);
                TuiAction::None
            }
            TuiKey::Down | TuiKey::Char('j') => {
                insp.move_selection(1);
                TuiAction::None
            }
            TuiKey::ScrollUp(n) => {
                insp.move_selection_clamped(-(n.max(1) as isize));
                TuiAction::None
            }
            TuiKey::ScrollDown(n) => {
                insp.move_selection_clamped(n.max(1) as isize);
                TuiAction::None
            }
            TuiKey::PageUp => {
                insp.move_selection_clamped(-8);
                TuiAction::None
            }
            TuiKey::PageDown => {
                insp.move_selection_clamped(8);
                TuiAction::None
            }
            TuiKey::Home | TuiKey::Char('g') => {
                insp.selected = 0;
                TuiAction::None
            }
            TuiKey::End | TuiKey::Char('G') => {
                insp.selected = insp.items.len().saturating_sub(1);
                TuiAction::None
            }
            TuiKey::Enter => {
                if let Some(target) = insp.enter_selected() {
                    TuiAction::LoadSubagentDetail(target)
                } else {
                    TuiAction::None
                }
            }
            TuiKey::Char('x') => {
                if let Some(item) = insp.selected_item()
                    && item.is_stoppable()
                {
                    TuiAction::StopInspectable(item.detail_target())
                } else {
                    TuiAction::None
                }
            }
            TuiKey::Char('r') => {
                insp.list_loading = true;
                TuiAction::RefreshSubagentList
            }
            TuiKey::Esc | TuiKey::CtrlC | TuiKey::Char('q') | TuiKey::InspectSubagents => {
                close_subagent_inspector(app);
                TuiAction::None
            }
            _ => TuiAction::None,
        },
        InspectorMode::Detail => match key {
            TuiKey::Esc => {
                insp.mode = InspectorMode::List;
                insp.detail_target = None;
                insp.detail_child_snapshot = None;
                insp.detail = None;
                insp.detail_error = None;
                insp.detail_loading = false;
                TuiAction::RefreshSubagentList
            }
            TuiKey::Char('q') | TuiKey::CtrlC | TuiKey::InspectSubagents => {
                close_subagent_inspector(app);
                TuiAction::None
            }
            TuiKey::Up | TuiKey::Char('k') => {
                insp.scroll_detail_by(-1);
                TuiAction::None
            }
            TuiKey::Down | TuiKey::Char('j') => {
                insp.scroll_detail_by(1);
                TuiAction::None
            }
            TuiKey::ScrollUp(n) => {
                insp.scroll_detail_by(-(n.max(1) as isize));
                TuiAction::None
            }
            TuiKey::ScrollDown(n) => {
                insp.scroll_detail_by(n.max(1) as isize);
                TuiAction::None
            }
            TuiKey::PageUp => {
                insp.scroll_detail_by(-10);
                TuiAction::None
            }
            TuiKey::PageDown => {
                insp.scroll_detail_by(10);
                TuiAction::None
            }
            TuiKey::Home | TuiKey::Char('g') => {
                insp.detail_scroll.set(0);
                insp.detail_follow.set(false);
                TuiAction::None
            }
            TuiKey::End | TuiKey::Char('G') => {
                let max = insp.detail_max_scroll.get();
                insp.detail_scroll.set(max);
                insp.detail_follow.set(true);
                TuiAction::None
            }
            TuiKey::Char('f') => {
                if insp.detail_follow.get() {
                    insp.detail_follow.set(false);
                } else {
                    let max = insp.detail_max_scroll.get();
                    insp.detail_scroll.set(max);
                    insp.detail_follow.set(true);
                }
                TuiAction::None
            }
            TuiKey::Char('x') => {
                if insp.detail_is_stoppable()
                    && let Some(target) = insp.detail_target.clone()
                {
                    TuiAction::StopInspectable(target)
                } else {
                    TuiAction::None
                }
            }
            TuiKey::Left | TuiKey::Char('[') => {
                if !insp.items.is_empty() {
                    if let Some(pos) = insp.detail_item_index() {
                        if insp.items.len() > 1 {
                            insp.selected = pos;
                            insp.move_selection(-1);
                            if let Some(target) = insp.enter_selected() {
                                return TuiAction::LoadSubagentDetail(target);
                            }
                        }
                    } else {
                        insp.selected = insp.selected.min(insp.items.len() - 1);
                        if let Some(target) = insp.enter_selected() {
                            return TuiAction::LoadSubagentDetail(target);
                        }
                    }
                }
                TuiAction::None
            }
            TuiKey::Right | TuiKey::Char(']') => {
                if !insp.items.is_empty() {
                    if let Some(pos) = insp.detail_item_index() {
                        if insp.items.len() > 1 {
                            insp.selected = pos;
                            insp.move_selection(1);
                            if let Some(target) = insp.enter_selected() {
                                return TuiAction::LoadSubagentDetail(target);
                            }
                        }
                    } else {
                        insp.selected = insp.selected.min(insp.items.len() - 1);
                        if let Some(target) = insp.enter_selected() {
                            return TuiAction::LoadSubagentDetail(target);
                        }
                    }
                }
                TuiAction::None
            }
            TuiKey::Char('r') => {
                if let Some(target) = insp.detail_target.clone() {
                    insp.detail_loading = true;
                    TuiAction::LoadSubagentDetail(target)
                } else {
                    TuiAction::None
                }
            }
            _ => TuiAction::None,
        },
    }
}

/// Sanitize untrusted text onto a single screen row with zero `\n`, `\r`, `\t`, or ANSI escapes.
fn sanitize_single_line(raw: &str) -> String {
    let cleaned = sanitize_terminal_text(raw);
    let mut out = String::with_capacity(cleaned.len());
    let mut prev_space = false;
    for ch in cleaned.chars() {
        if ch == '\n' || ch == '\r' || ch == '\t' {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = ch == ' ';
        }
    }
    out.trim_end().to_string()
}

fn push_wrapped_multiline(
    lines: &mut Vec<String>,
    raw: &str,
    wrap_w: usize,
    indent: &str,
    color_prefix: &str,
    color_suffix: &str,
) {
    let cleaned = sanitize_terminal_text(raw);
    for raw_line in cleaned.lines() {
        let single = sanitize_single_line(raw_line);
        if single.is_empty() {
            lines.push(String::new());
        } else {
            for wrapped in wrap_plain_cols(&single, wrap_w) {
                lines.push(format!("{indent}{color_prefix}{wrapped}{color_suffix}"));
            }
        }
    }
}

fn format_compact_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", (n as f64) / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", (n as f64) / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_usage_meta(usage: &UsageTotals) -> Option<String> {
    if usage.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    let total_in = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    if total_in > 0 || usage.output_tokens > 0 {
        parts.push(format!(
            "{} in / {} out",
            format_compact_tokens(total_in),
            format_compact_tokens(usage.output_tokens)
        ));
    }
    if let Some(cost) = usage.format_cost_label() {
        parts.push(cost);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn format_byte_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", (bytes as f64) / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", (bytes as f64) / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

fn status_glyph(status: SubagentInspectStatus) -> (&'static str, &'static str) {
    match status {
        SubagentInspectStatus::Running | SubagentInspectStatus::Settling => (CYAN, "●"),
        SubagentInspectStatus::Settled => (GREEN, "✓"),
        SubagentInspectStatus::Failed => (RED, "✗"),
        SubagentInspectStatus::Killed => (DIM, "⊘"),
    }
}

fn bg_status_glyph(status: BgJobStatus) -> (&'static str, &'static str) {
    match status {
        BgJobStatus::Running => (CYAN, "●"),
        BgJobStatus::Exited => (GREEN, "✓"),
        BgJobStatus::Stopped => (DIM, "⊘"),
    }
}

fn child_status_glyph(c: &ChildCliSummary) -> (&'static str, &'static str, &str) {
    let status = c.canonical_status();
    match status {
        "exited" => (DIM, "⊘", "exited"),
        "blocked" => (RED, "!", "blocked"),
        "standby" => (YELLOW, "◷", "standby"),
        "working" => (CYAN, "●", "working"),
        _ => (GREEN, "✓", "idle"),
    }
}

fn build_detail_body_lines(insp: &SubagentInspectorState, w: usize) -> Vec<String> {
    let wrap_w = w.saturating_sub(4).max(16);
    let mut lines = Vec::new();
    if let Some(ref err) = insp.detail_error {
        push_wrapped_multiline(
            &mut lines,
            &format!("Error: {err}"),
            wrap_w,
            " ",
            RED,
            RESET,
        );
        return lines;
    }
    let Some(ref data) = insp.detail else {
        if insp.detail_loading {
            lines.push(format!(" {DIM}Loading live output…{RESET}"));
        } else {
            lines.push(format!(" {DIM}No output captured yet.{RESET}"));
        }
        return lines;
    };

    match data {
        InspectorDetailData::Subagent(d) => {
            let (scol, sglyph) = status_glyph(d.summary.status);
            let mut meta = vec![
                format!("{scol}{sglyph} {}{RESET}", d.summary.status.as_str()),
                format!(
                    "{DIM}{}/{}{RESET}",
                    sanitize_single_line(&d.summary.provider),
                    sanitize_single_line(&d.summary.model)
                ),
            ];
            if !d.summary.effort.is_empty() {
                meta.push(format!(
                    "{DIM}effort {}{RESET}",
                    sanitize_single_line(&d.summary.effort)
                ));
            }
            if d.summary.read_only {
                meta.push(format!("{CYAN}read-only{RESET}"));
            }
            lines.push(format!(" {}", meta.join("  ·  ")));

            if let Some(ref usage) = d.usage
                && let Some(usage_label) = format_usage_meta(usage)
            {
                lines.push(format!(" {DIM}Usage:{RESET}   {usage_label}"));
            }

            if !d.summary.paths.is_empty() {
                let claimed = sanitize_single_line(&d.summary.paths.join(", "));
                for (i, l) in wrap_plain_cols(&claimed, wrap_w.saturating_sub(9).max(12))
                    .into_iter()
                    .enumerate()
                {
                    if i == 0 {
                        lines.push(format!(" {DIM}Claimed:{RESET} {l}"));
                    } else {
                        lines.push(format!("          {l}"));
                    }
                }
            }
            if !d.touched.is_empty() {
                let touched = sanitize_single_line(&d.touched.join(", "));
                for (i, l) in wrap_plain_cols(&touched, wrap_w.saturating_sub(9).max(12))
                    .into_iter()
                    .enumerate()
                {
                    if i == 0 {
                        lines.push(format!(" {GREEN}Touched:{RESET} {l}"));
                    } else {
                        lines.push(format!("          {l}"));
                    }
                }
            }
            lines.push(String::new());

            lines.push(format!(" {BLUE_BOLD}TASK{RESET}"));
            push_wrapped_multiline(&mut lines, &d.brief, wrap_w, "   ", "", "");

            if !d.events.is_empty() {
                lines.push(String::new());
                lines.push(format!(" {BLUE_BOLD}ACTIVITY ({}){RESET}", d.events.len()));
                for ev in &d.events {
                    let (tag_color, marker) = match ev.kind {
                        SubagentTraceKind::ToolStart => (YELLOW, "…"),
                        SubagentTraceKind::ToolEnd => match ev.ok {
                            Some(false) => (RED, "✗"),
                            _ => (GREEN, "✓"),
                        },
                        SubagentTraceKind::ToolOutput => (DIM, "↳"),
                        SubagentTraceKind::Assistant => (CYAN, "◆"),
                        SubagentTraceKind::Outbox => (CYAN, "·"),
                        SubagentTraceKind::Inbox => (MAGENTA, "→"),
                        SubagentTraceKind::Intervention => (YELLOW, "!"),
                        SubagentTraceKind::Start => (DIM, "▸"),
                        SubagentTraceKind::Settled => match ev.ok {
                            Some(false) => (RED, "✗"),
                            _ => (GREEN, "✓"),
                        },
                    };
                    let safe_label = sanitize_single_line(&ev.label);
                    if ev.detail.is_empty() {
                        lines.push(format!("   {tag_color}{marker} {safe_label}{RESET}"));
                    } else if matches!(
                        ev.kind,
                        SubagentTraceKind::Assistant | SubagentTraceKind::ToolOutput
                    ) || ev.detail.contains('\n')
                    {
                        lines.push(format!("   {tag_color}{marker} {safe_label}{RESET}"));
                        push_wrapped_multiline(
                            &mut lines,
                            &ev.detail,
                            wrap_w.saturating_sub(2).max(14),
                            "     ",
                            DIM,
                            RESET,
                        );
                    } else {
                        let summary = sanitize_single_line(&ev.detail);
                        lines.push(format!(
                            "   {tag_color}{marker} {safe_label}{RESET} {DIM}{summary}{RESET}"
                        ));
                    }
                }
            }

            if let Some(ref res) = d.result {
                lines.push(String::new());
                lines.push(format!(" {GREEN}{BOLD}RESULT{RESET}"));
                push_wrapped_multiline(&mut lines, res, wrap_w, "   ", "", "");
            }
            if let Some(ref err) = d.error {
                lines.push(String::new());
                lines.push(format!(" {RED}{BOLD}ERROR{RESET}"));
                push_wrapped_multiline(&mut lines, err, wrap_w, "   ", RED, RESET);
            }
        }
        InspectorDetailData::BgJob(d) => {
            let m = &d.summary.manifest;
            let (scol, sglyph) = bg_status_glyph(m.status);
            let mut meta = vec![format!("{scol}{sglyph} {}{RESET}", m.status.as_str())];
            if let Some(code) = m.exit_code {
                let ccol = if code == 0 { GREEN } else { RED };
                meta.push(format!("{ccol}exit {code}{RESET}"));
            }
            meta.push(format!("{DIM}pid {} · pgid {}{RESET}", m.pid, m.pgid));
            if let Some(ref run_id) = m.run_id {
                meta.push(format!(
                    "{CYAN}subagent {}{RESET}",
                    sanitize_single_line(run_id)
                ));
            }
            meta.push(format!(
                "{DIM}{}{RESET}",
                format_byte_size(d.summary.log_bytes)
            ));
            lines.push(format!(" {}", meta.join("  ·  ")));
            if !m.cwd.is_empty() {
                lines.push(format!(
                    " {DIM}CWD:{RESET} {}",
                    sanitize_single_line(&m.cwd)
                ));
            }
            if let Some(ref lp) = d.log_path {
                lines.push(format!(" {DIM}Log:{RESET} {}", sanitize_single_line(lp)));
            }
            lines.push(String::new());

            lines.push(format!(" {BLUE_BOLD}COMMAND{RESET}"));
            push_wrapped_multiline(&mut lines, &m.command, wrap_w, "   ", "", "");

            lines.push(String::new());
            if d.truncated {
                lines.push(format!(
                    " {BLUE_BOLD}OUTPUT{RESET}  {DIM}(showing newest tail of {}){RESET}",
                    format_byte_size(d.summary.log_bytes)
                ));
            } else {
                lines.push(format!(" {BLUE_BOLD}OUTPUT{RESET}"));
            }
            if d.output.trim().is_empty() {
                lines.push(format!("   {DIM}(no output yet){RESET}"));
            } else {
                push_wrapped_multiline(&mut lines, &d.output, wrap_w, "   ", "", "");
            }
        }
        InspectorDetailData::ChildSession { transcript } => {
            let live_meta = insp
                .detail_target
                .as_ref()
                .map(InspectorDetailTarget::key)
                .and_then(|k| {
                    insp.items.iter().find_map(|it| match it {
                        InspectableAgent::ChildSession(c) if it.key() == k => Some(c),
                        _ => None,
                    })
                })
                .or(insp.detail_child_snapshot.as_ref());

            if let Some(c) = live_meta {
                let (scol, sglyph, sstate) = child_status_glyph(c);
                let mut meta = vec![format!("{scol}{sglyph} {sstate}{RESET}")];
                if let Some(ref cli) = c.cli {
                    meta.push(format!("{MAGENTA}{}{RESET}", sanitize_single_line(cli)));
                }
                if let Some(ref model) = c.model {
                    meta.push(format!("{DIM}{}{RESET}", sanitize_single_line(model)));
                }
                if !c.review_tasks.is_empty() {
                    meta.push(format!(
                        "{YELLOW}reviewer ({}){RESET}",
                        sanitize_single_line(&c.review_tasks.join(", "))
                    ));
                }
                if !c.active_subagent_ids.is_empty() {
                    meta.push(format!(
                        "{CYAN}+{} sub ({}){RESET}",
                        c.active_subagent_ids.len(),
                        sanitize_single_line(&c.active_subagent_ids.join(", "))
                    ));
                }
                if c.active_bg_jobs > 0 {
                    meta.push(format!("{CYAN}+{} bg{RESET}", c.active_bg_jobs));
                }
                lines.push(format!(" {}", meta.join("  ·  ")));
                if !c.waiting_on_tasks.is_empty() {
                    lines.push(format!(
                        " {YELLOW}Waiting on:{RESET} {}",
                        sanitize_single_line(&c.waiting_on_tasks.join(", "))
                    ));
                }
                if let Some(ref reason) = c.blocked_reason {
                    push_wrapped_multiline(
                        &mut lines,
                        &format!("Blocked: {reason}"),
                        wrap_w,
                        " ",
                        RED,
                        RESET,
                    );
                }
                lines.push(String::new());
            }
            if transcript.trim().is_empty() {
                lines.push(format!(" {DIM}(no transcript captured yet){RESET}"));
            } else {
                push_wrapped_multiline(&mut lines, transcript, wrap_w, " ", "", "");
            }
        }
    }
    lines
}

/// Render the full-screen inspector overlay rows (exact height `rows`) and hardware cursor (`None`).
pub fn render_subagent_inspector_screen(
    app: &TuiApp,
    cols: usize,
    rows: usize,
) -> (Vec<String>, Option<(usize, usize)>) {
    let w = cols.max(24);
    let h = rows.max(8);
    let Some(insp) = &app.subagent_inspector else {
        return (vec![String::new(); h], None);
    };

    let active_count = insp.items.iter().filter(|i| i.is_active()).count();
    let total_count = insp.items.len();

    let header = match insp.mode {
        InspectorMode::List => {
            let count_meta = if insp.list_loading && total_count == 0 {
                "loading…".to_string()
            } else {
                format!("{active_count} active · {total_count} total")
            };
            format!(
                " {AMBER_BOLD}▸{RESET} {BOLD}Agents & Background Tasks{RESET}  {DIM}·  {count_meta}{RESET}"
            )
        }
        InspectorMode::Detail => {
            let title = match &insp.detail_target {
                Some(InspectorDetailTarget::Subagent { run_id, .. }) => {
                    format!("Subagent {}", sanitize_single_line(run_id))
                }
                Some(InspectorDetailTarget::BgJob { job_id, .. }) => {
                    format!("Background {}", sanitize_single_line(job_id))
                }
                Some(InspectorDetailTarget::ChildSession { terminal_id, .. }) => {
                    let meta = insp
                        .items
                        .iter()
                        .find_map(|it| match it {
                            InspectableAgent::ChildSession(c) if c.terminal_id == *terminal_id => {
                                Some(c)
                            }
                            _ => None,
                        })
                        .or(insp.detail_child_snapshot.as_ref());
                    match meta {
                        Some(c) => match c.cli.as_deref() {
                            Some(cli) => format!(
                                "{} ({})",
                                sanitize_single_line(&c.title),
                                sanitize_single_line(cli)
                            ),
                            None => sanitize_single_line(&c.title),
                        },
                        None => sanitize_single_line(terminal_id),
                    }
                }
                None => "Inspector".to_string(),
            };
            let pos = match insp.detail_item_index() {
                Some(idx) if total_count > 1 => {
                    format!("  {DIM}({}/{}){RESET}", idx + 1, total_count)
                }
                None => format!("  {DIM}(closed){RESET}"),
                _ => String::new(),
            };
            format!(" {AMBER_BOLD}▸{RESET} {BOLD}{title}{RESET}{pos}")
        }
    };

    let rule = format!("{DIM}{}{RESET}", "─".repeat(w));
    // Layout: header (1) + top rule (1) + body (h - 4) + bottom rule (1) + footer (1)
    let body_h = h.saturating_sub(4).max(1);
    let mut body_lines: Vec<String> = Vec::new();
    let mut detail_scroll_badge = String::new();

    match insp.mode {
        InspectorMode::List => {
            if insp.items.is_empty() {
                body_lines.push(String::new());
                if insp.list_loading {
                    body_lines.push(format!(
                        " {DIM}Scanning subagents, background commands, and child sessions…{RESET}"
                    ));
                } else {
                    body_lines.push(format!(
                        " {DIM}No background subagents, commands, or child CLI sessions found.{RESET}"
                    ));
                    body_lines.push(format!(
                        " {DIM}Spawn a subagent, run bash(background=true), or hand off to another CLI to inspect it here.{RESET}"
                    ));
                }
            } else {
                let mut rows_built: Vec<(Option<usize>, String)> = Vec::new();
                let mut added_sub_hdr = false;
                let mut added_bg_hdr = false;
                let mut added_cli_hdr = false;
                for (idx, item) in insp.items.iter().enumerate() {
                    let is_sel = idx == insp.selected;
                    match item {
                        InspectableAgent::Subagent(s) => {
                            if !added_sub_hdr {
                                added_sub_hdr = true;
                                rows_built.push((None, format!(" {BLUE_BOLD}SUBAGENTS{RESET}")));
                            }
                            let (scol, glyph) = status_glyph(s.status);
                            let marker = if is_sel { "▸" } else { " " };
                            let kind_tag = if s.read_only { "ro" } else { "sub" };
                            let activity = s.latest_activity.as_deref().unwrap_or(s.task.as_str());
                            let safe_id = sanitize_single_line(&s.run_id);
                            let safe_model = sanitize_single_line(&s.model);
                            let safe_act = sanitize_single_line(activity);
                            let line = if is_sel {
                                format!(
                                    "{SELECT_HL} {marker} {glyph} {safe_id:<6} [{kind_tag}]  {safe_act}  ({safe_model})"
                                )
                            } else {
                                format!(
                                    " {marker} {scol}{glyph}{RESET} {BOLD}{safe_id:<6}{RESET} {DIM}[{kind_tag}]{RESET}  {safe_act}  {DIM}{safe_model}{RESET}"
                                )
                            };
                            rows_built.push((Some(idx), line));
                        }
                        InspectableAgent::BgJob { summary, .. } => {
                            if !added_bg_hdr {
                                if added_sub_hdr {
                                    rows_built.push((None, String::new()));
                                }
                                added_bg_hdr = true;
                                rows_built.push((
                                    None,
                                    format!(" {BLUE_BOLD}BACKGROUND COMMANDS{RESET}"),
                                ));
                            }
                            let m = &summary.manifest;
                            let (scol, glyph) = bg_status_glyph(m.status);
                            let marker = if is_sel { "▸" } else { " " };
                            let safe_id = sanitize_single_line(&m.job_id);
                            let safe_cmd = sanitize_single_line(&m.command);
                            let tail_part = summary
                                .latest_output
                                .as_deref()
                                .map(|t| format!(" · {}", sanitize_single_line(t)))
                                .unwrap_or_default();
                            let owner_part = m
                                .run_id
                                .as_deref()
                                .map(|r| format!(" [{}]", sanitize_single_line(r)))
                                .unwrap_or_default();
                            let size_part = format_byte_size(summary.log_bytes);
                            let line = if is_sel {
                                format!(
                                    "{SELECT_HL} {marker} {glyph} {safe_id:<8}{owner_part}  {safe_cmd}{tail_part}  ({size_part})"
                                )
                            } else {
                                format!(
                                    " {marker} {scol}{glyph}{RESET} {BOLD}{safe_id:<8}{RESET}{CYAN}{owner_part}{RESET}  {safe_cmd}{DIM}{tail_part}  {size_part}{RESET}"
                                )
                            };
                            rows_built.push((Some(idx), line));
                        }
                        InspectableAgent::ChildSession(c) => {
                            if !added_cli_hdr {
                                if added_sub_hdr || added_bg_hdr {
                                    rows_built.push((None, String::new()));
                                }
                                added_cli_hdr = true;
                                rows_built.push((
                                    None,
                                    format!(" {BLUE_BOLD}CHILD & PEER CLI SESSIONS{RESET}"),
                                ));
                            }
                            let (scol, glyph, status_label) = child_status_glyph(c);
                            let marker = if is_sel { "▸" } else { " " };
                            let cli_tag = sanitize_single_line(c.cli.as_deref().unwrap_or("agent"));
                            let rel = if c.is_direct_child { "child" } else { "peer" };
                            let safe_title = sanitize_single_line(&c.title);
                            let mut badges = Vec::new();
                            if !c.review_tasks.is_empty() {
                                badges.push(format!(
                                    "review {}",
                                    sanitize_single_line(&c.review_tasks.join(","))
                                ));
                            }
                            if status_label == "standby" || status_label == "blocked" {
                                badges.push(status_label.to_string());
                            }
                            if !c.active_subagent_ids.is_empty() {
                                badges.push(format!("+{} sub", c.active_subagent_ids.len()));
                            }
                            if c.active_bg_jobs > 0 {
                                badges.push(format!("+{} bg", c.active_bg_jobs));
                            }
                            let badge_part = if badges.is_empty() {
                                String::new()
                            } else {
                                format!("  [{}]", badges.join(" · "))
                            };
                            let model_part = c
                                .model
                                .as_deref()
                                .map(|m| format!("  {}", sanitize_single_line(m)))
                                .unwrap_or_default();
                            let line = if is_sel {
                                format!(
                                    "{SELECT_HL} {marker} {glyph} {safe_title}  [{cli_tag} · {rel}]{badge_part}{model_part}"
                                )
                            } else {
                                format!(
                                    " {marker} {scol}{glyph}{RESET} {BOLD}{safe_title}{RESET}  {MAGENTA}[{cli_tag}]{RESET} {DIM}{rel}{RESET}{YELLOW}{badge_part}{RESET}{DIM}{model_part}{RESET}"
                                )
                            };
                            rows_built.push((Some(idx), line));
                        }
                    }
                }
                let sel_row = rows_built
                    .iter()
                    .position(|(i, _)| *i == Some(insp.selected))
                    .unwrap_or(0);
                let total_rows = rows_built.len();
                let start = if total_rows <= body_h {
                    0
                } else {
                    sel_row
                        .saturating_sub(body_h / 2)
                        .min(total_rows.saturating_sub(body_h))
                };
                let end = (start + body_h).min(total_rows);
                for (_, line) in &rows_built[start..end] {
                    let padded = if visible_width(line) < w && line.starts_with(SELECT_HL) {
                        format!(
                            "{line}{}",
                            " ".repeat(w.saturating_sub(visible_width(line)))
                        )
                    } else {
                        line.clone()
                    };
                    body_lines.push(padded);
                }
            }
        }
        InspectorMode::Detail => {
            let all = build_detail_body_lines(insp, w);
            let max_scroll = all.len().saturating_sub(body_h);
            insp.detail_max_scroll.set(max_scroll);
            let start = if insp.detail_follow.get() {
                if insp.detail_error.is_none() {
                    insp.detail_scroll.set(max_scroll);
                }
                max_scroll
            } else {
                let clamped = insp.detail_scroll.get().min(max_scroll);
                if insp.detail_error.is_none() {
                    insp.detail_scroll.set(clamped);
                }
                clamped
            };
            let end = (start + body_h).min(all.len());
            body_lines.extend(all[start..end].iter().cloned());
            if max_scroll > 0 {
                if insp.detail_follow.get() {
                    detail_scroll_badge = "  ·  [FOLLOW]".to_string();
                } else {
                    detail_scroll_badge = format!("  ·  {}/{}", end.min(all.len()), all.len());
                }
            }
        }
    }

    let footer = match insp.mode {
        InspectorMode::List => {
            let stop_hint = if insp
                .selected_item()
                .is_some_and(InspectableAgent::is_stoppable)
            {
                "x stop  ·  "
            } else {
                ""
            };
            format!(
                " {DIM}↑/↓ select  ·  Enter inspect  ·  {stop_hint}r refresh  ·  Esc close{RESET}"
            )
        }
        InspectorMode::Detail => {
            let switch =
                if total_count > 1 || (total_count > 0 && insp.detail_item_index().is_none()) {
                    "←/→ switch  ·  "
                } else {
                    ""
                };
            let stop_hint = if insp.detail_is_stoppable() {
                "x stop  ·  "
            } else {
                ""
            };
            format!(
                " {DIM}↑/↓ scroll  ·  f follow  ·  {switch}{stop_hint}r refresh  ·  Esc back  ·  q close{detail_scroll_badge}{RESET}"
            )
        }
    };

    let mut out = Vec::with_capacity(h);
    out.push(truncate_ansi_line(&header, w));
    out.push(truncate_ansi_line(&rule, w));
    for line in body_lines.into_iter().take(body_h) {
        out.push(truncate_ansi_line(&line, w));
    }
    while out.len() + 2 < h {
        out.push(String::new());
    }
    out.push(truncate_ansi_line(&rule, w));
    out.push(truncate_ansi_line(&footer, w));
    (out, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::{FrontMatterDiagnostics, InstructionLoad};
    use crate::models::EffortLevel;
    use crate::tui::state::{ChoiceItem, ChoiceKind, ChoiceOverlay, TuiSessionConfig};
    use selt_shared::bg_jobs::{BG_JOB_VERSION, BgJobManifest};
    use selt_shared::permissions::AgentPermissionMode;
    use selt_shared::subagent_inspector::SubagentTraceEvent;
    use serde_json::json;
    use std::path::PathBuf;

    fn test_app() -> TuiApp {
        TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        })
    }

    fn sample_items() -> Vec<InspectableAgent> {
        vec![
            InspectableAgent::Subagent(SubagentInspectSummary {
                parent_terminal_id: "term-1".to_string(),
                run_id: "bg-1".to_string(),
                task: "Audit auth module".to_string(),
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-5".to_string(),
                effort: "medium".to_string(),
                read_only: true,
                paths: vec![],
                status: SubagentInspectStatus::Running,
                created_at: 1000,
                settled_at: None,
                latest_activity: Some("read_file src/auth.rs".to_string()),
                touched_count: 0,
                error: None,
            }),
            InspectableAgent::BgJob {
                summary: BgJobSummary {
                    manifest: BgJobManifest {
                        version: BG_JOB_VERSION,
                        job_id: "bgcmd-1".to_string(),
                        terminal_id: "term-1".to_string(),
                        run_id: None,
                        owner_pid: 1234,
                        pid: 5678,
                        pgid: 5678,
                        command: "npm run dev".to_string(),
                        cwd: "/tmp/app".to_string(),
                        started_at: 1500,
                        ended_at: None,
                        exit_code: None,
                        status: BgJobStatus::Running,
                    },
                    latest_output: Some("ready on :3000".to_string()),
                    log_bytes: 512,
                },
                local_only: false,
            },
            InspectableAgent::ChildSession(ChildCliSummary {
                terminal_id: "term-2".to_string(),
                session_id: Some("sess-2".to_string()),
                title: "Codex worker".to_string(),
                cli: Some("codex".to_string()),
                model: Some("gpt-5".to_string()),
                status: Some("working".to_string()),
                busy: true,
                exited: false,
                is_direct_child: true,
                waiting_on_tasks: Vec::new(),
                blocked_reason: None,
                review_tasks: vec!["T1".to_string()],
                active_subagent_ids: vec!["sub-a".to_string()],
                active_bg_jobs: 1,
            }),
        ]
    }

    #[test]
    fn keyboard_navigation_up_down_enter_stop_detail_esc_back_and_exit() {
        let mut app = test_app();
        app.composer = "keep my draft".to_string();
        app.cursor_chars = 5;

        // Open via Ctrl+O preserves draft
        let act = app.handle_key(TuiKey::InspectSubagents);
        assert_eq!(act, TuiAction::RefreshSubagentList);
        assert!(app.subagent_inspector.is_some());

        app.subagent_inspector
            .as_mut()
            .unwrap()
            .apply_list(sample_items());
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 0);

        // Down selects second item (bg job), x stops it
        assert_eq!(app.handle_key(TuiKey::Down), TuiAction::None);
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 1);
        let stop_act = app.handle_key(TuiKey::Char('x'));
        assert!(matches!(
            stop_act,
            TuiAction::StopInspectable(InspectorDetailTarget::BgJob { ref job_id, .. }) if job_id == "bgcmd-1"
        ));

        // Up returns to first item (subagent)
        assert_eq!(app.handle_key(TuiKey::Up), TuiAction::None);
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 0);

        // Enter opens detail and requests load
        let enter_act = app.handle_key(TuiKey::Enter);
        assert!(matches!(
            enter_act,
            TuiAction::LoadSubagentDetail(InspectorDetailTarget::Subagent { ref run_id, .. }) if run_id == "bg-1"
        ));
        assert_eq!(
            app.subagent_inspector.as_ref().unwrap().mode,
            InspectorMode::Detail
        );

        // Right cycles to bg job, Right again cycles to child CLI
        let right_bg = app.handle_key(TuiKey::Right);
        assert!(matches!(
            right_bg,
            TuiAction::LoadSubagentDetail(InspectorDetailTarget::BgJob { ref job_id, .. }) if job_id == "bgcmd-1"
        ));
        let right_cli = app.handle_key(TuiKey::Right);
        assert!(matches!(
            right_cli,
            TuiAction::LoadSubagentDetail(InspectorDetailTarget::ChildSession { ref terminal_id, .. }) if terminal_id == "term-2"
        ));
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 2);

        // First Esc returns from Detail to List
        let back_act = app.handle_key(TuiKey::Esc);
        assert_eq!(back_act, TuiAction::RefreshSubagentList);
        assert_eq!(
            app.subagent_inspector.as_ref().unwrap().mode,
            InspectorMode::List
        );

        // Second Esc closes inspector and restores composer draft
        assert_eq!(app.handle_key(TuiKey::Esc), TuiAction::None);
        assert!(app.subagent_inspector.is_none());
        assert_eq!(app.composer, "keep my draft");
        assert_eq!(app.cursor_chars, 5);
    }

    #[test]
    fn detail_scroll_steps_from_bottom_without_teleporting_and_rearms_follow() {
        let mut app = test_app();
        app.subagent_inspector = Some(SubagentInspectorState::open_new(String::new(), 0));
        let insp = app.subagent_inspector.as_mut().unwrap();
        insp.apply_list(sample_items());
        let target = insp.enter_selected().unwrap();
        let long_transcript = (1..=40)
            .map(|i| format!("output line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        insp.apply_detail(
            &target,
            Ok(InspectorDetailData::ChildSession {
                transcript: long_transcript,
            }),
        );

        // Initial render populates detail_max_scroll and pins to bottom with detail_follow = true.
        let (rows, _) = render_subagent_inspector_screen(&app, 80, 14);
        assert_eq!(rows.len(), 14);
        let max_scroll = app
            .subagent_inspector
            .as_ref()
            .unwrap()
            .detail_max_scroll
            .get();
        assert!(
            max_scroll > 5,
            "expected scrollable content, got {max_scroll}"
        );
        assert!(app.subagent_inspector.as_ref().unwrap().detail_follow.get());

        // Single Up steps one line up from max_scroll (never teleports to 0).
        let _ = app.handle_key(TuiKey::Up);
        let insp = app.subagent_inspector.as_ref().unwrap();
        assert!(!insp.detail_follow.get());
        assert_eq!(insp.detail_scroll.get(), max_scroll - 1);

        // Single Down clamps at max_scroll and re-enables follow.
        let _ = app.handle_key(TuiKey::Down);
        let insp = app.subagent_inspector.as_ref().unwrap();
        assert!(insp.detail_follow.get());
        assert_eq!(insp.detail_scroll.get(), max_scroll);

        // Extra Down never grows past max_scroll.
        let _ = app.handle_key(TuiKey::Down);
        assert_eq!(
            app.subagent_inspector.as_ref().unwrap().detail_scroll.get(),
            max_scroll
        );

        // Pressing 'f' at the bottom pauses follow-tail and stays paused across redraws.
        let _ = app.handle_key(TuiKey::Char('f'));
        assert!(!app.subagent_inspector.as_ref().unwrap().detail_follow.get());
        let _ = render_subagent_inspector_screen(&app, 80, 14);
        assert!(
            !app.subagent_inspector.as_ref().unwrap().detail_follow.get(),
            "redraw must not forcibly re-arm detail_follow after pressing 'f'"
        );
        // Pressing 'f' again re-enables follow-tail.
        let _ = app.handle_key(TuiKey::Char('f'));
        assert!(app.subagent_inspector.as_ref().unwrap().detail_follow.get());
    }

    #[test]
    fn renders_zero_raw_newlines_in_list_and_detail_even_on_multiline_untrusted_text() {
        let mut app = test_app();
        app.subagent_inspector = Some(SubagentInspectorState::open_new(String::new(), 0));
        let mut items = sample_items();
        if let InspectableAgent::Subagent(ref mut s) = items[0] {
            s.task = "line1\nline2\r\nline3".to_string();
            s.latest_activity = Some("act1\nact2".to_string());
        }
        let insp = app.subagent_inspector.as_mut().unwrap();
        insp.apply_list(items);
        let (list_rows, _) = render_subagent_inspector_screen(&app, 80, 20);
        for row in &list_rows {
            assert!(
                !row.contains('\n') && !row.contains('\r'),
                "bad row: {row:?}"
            );
        }

        let target = app
            .subagent_inspector
            .as_mut()
            .unwrap()
            .enter_selected()
            .unwrap();
        let detail = SubagentInspectDetail {
            summary: match &sample_items()[0] {
                InspectableAgent::Subagent(s) => {
                    let mut c = s.clone();
                    c.paths = vec!["a.rs\nb.rs".to_string()];
                    c
                }
                _ => unreachable!(),
            },
            brief: "task\nwith\nnewlines".to_string(),
            touched: vec!["x.rs\ny.rs".to_string()],
            events: vec![SubagentTraceEvent {
                kind: SubagentTraceKind::Outbox,
                label: "msg\nlabel".to_string(),
                detail: "body line 1\nbody line 2".to_string(),
                ok: None,
                ts_ms: Some(1234),
            }],
            result: Some("ok\nline2".to_string()),
            error: Some("err\nline2".to_string()),
            usage: Some(UsageTotals {
                input_tokens: 1_500,
                output_tokens: 400,
                cost_nano_usd: Some(25_000_000),
                ..Default::default()
            }),
        };
        app.subagent_inspector
            .as_mut()
            .unwrap()
            .apply_detail(&target, Ok(InspectorDetailData::Subagent(Box::new(detail))));
        let (detail_rows, _) = render_subagent_inspector_screen(&app, 80, 30);
        for row in &detail_rows {
            assert!(
                !row.contains('\n') && !row.contains('\r'),
                "bad row: {row:?}"
            );
        }
        let joined = detail_rows.join("\n");
        assert!(joined.contains("1.5k in / 400 out"));
    }

    #[test]
    fn open_choice_closes_inspector_without_losing_composer_draft() {
        let mut app = test_app();
        app.composer = "important draft".to_string();
        app.cursor_chars = 9;
        let _ = app.open_subagent_inspector();
        assert!(app.subagent_inspector.is_some());

        app.open_choice(ChoiceOverlay {
            kind: ChoiceKind::BashApproval {
                request_id: "req-1".to_string(),
                command: "rm -rf /tmp/x".to_string(),
            },
            prompt: "Approve bash?".to_string(),
            items: vec![
                ChoiceItem {
                    label: "Approve".into(),
                    value: "approve".into(),
                    description: String::new(),
                },
                ChoiceItem {
                    label: "Deny".into(),
                    value: "deny".into(),
                    description: String::new(),
                },
            ],
            selected: 0,
        });
        assert!(app.subagent_inspector.is_none());
        assert!(app.choice.is_some());

        // Cancelling approval restores original draft preserved before inspector opened.
        let act = app.handle_key(TuiKey::Esc);
        assert!(matches!(act, TuiAction::CancelChoice { .. }));
        assert_eq!(app.composer, "important draft");
        assert_eq!(app.cursor_chars, 9);
    }

    #[test]
    fn parse_live_child_sessions_filters_shell_tabs_and_parses_enriched_metadata() {
        let raw = vec![
            json!({
                "terminalId": "term-shell",
                "kind": "shell",
                "title": "zsh",
                "busy": false,
                "exited": false
            }),
            json!({
                "terminalId": "term-self",
                "isSelf": true,
                "kind": "agent",
                "title": "Self"
            }),
            json!({
                "terminalId": "term-child",
                "parentTerminalId": "term-1",
                "kind": "agent",
                "title": "Reviewer",
                "cli": "codex",
                "model": "gpt-5",
                "status": "standby",
                "busy": false,
                "exited": false,
                "waitingOnTasks": ["T2"],
                "reviewTasks": ["T1"],
                "activeSubagentIds": ["bg-1"],
                "activeBgJobs": 2
            }),
        ];
        let parsed = parse_live_child_sessions(&raw, Some("term-1"));
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].terminal_id, "term-child");
        assert!(parsed[0].is_direct_child);
        assert_eq!(parsed[0].canonical_status(), "standby");
        assert_eq!(parsed[0].review_tasks, vec!["T1"]);
        assert_eq!(parsed[0].waiting_on_tasks, vec!["T2"]);
        assert_eq!(parsed[0].active_subagent_ids, vec!["bg-1"]);
        assert_eq!(parsed[0].active_bg_jobs, 2);
    }

    #[test]
    fn down_arrow_on_empty_composer_opens_inspector_for_subagents_or_bg_jobs() {
        let mut app = test_app();
        app.active_subagents = 2;
        assert_eq!(app.handle_key(TuiKey::Down), TuiAction::RefreshSubagentList);
        assert!(app.subagent_inspector.is_some());

        let mut app_bg = test_app();
        app_bg.active_bg_jobs = 1;
        assert_eq!(
            app_bg.handle_key(TuiKey::Down),
            TuiAction::RefreshSubagentList
        );
        assert!(app_bg.subagent_inspector.is_some());
    }
}
