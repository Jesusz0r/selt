//! Unified keyboard-navigable inspector for background subagents (`spawn_subagent`),
//! external CLI internal subagents (`SubagentStart`), and delegated child CLI sessions
//! (`handoff` / sibling agent tabs).
//!
//! Follows Selt's Mineral Precision UI Design System (`docs/reference/UI-DESIGN-SYSTEM.md`):
//! - Single modal (`ActiveModal::SubagentInspector`) that transitions in-place between
//!   List and Detail views (never nested modals).
//! - Keyboard-first flow: `Up`/`Down` (or `j`/`k`) selects, `Enter` drills into Detail
//!   (or opens a live child tab from Detail), `Left`/`Right` switches siblings in Detail,
//!   `Esc` returns from Detail to List and `Esc` again closes and restores focus.
//! - Zero blocking FS I/O on the Rune UI thread (`LatestJobWorker` with synchronous
//!   fallback when `bg_wake.is_none()` for deterministic headless Rune tests).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, PathBuf};
use std::time::{Duration, Instant};

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, Key, KeyEvent, ScrollSpec, Tx, col, el, row, spacer, text};
use selt_editor::model::EditorContent;
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::external_cli::transcript::{
    allowed_transcript_roots_for_cli, format_vt_fallback_session_read,
    read_external_transcript_session,
};
use selt_runtime::plan_board::{BoardSessionStatus, PlanTaskState};
use selt_runtime::secret_vault::SecretRedactor;
use selt_runtime::verify::{VerifyInfo, VerifyState};
use selt_shared::bg_jobs::{
    BgJobDetail, BgJobStatus, BgJobSummary, bg_job_number, list_bg_jobs_for_terminals,
    load_bg_job_detail, request_bg_job_stop,
};
use selt_shared::subagent_inspector::{
    SubagentInspectDetail, SubagentInspectStatus, SubagentInspectSummary, SubagentTraceKind,
    list_subagent_runs_for_terminals, load_subagent_detail,
};
use selt_shared::subagent_wire::write_subagent_cancel_marker;
use selt_shared::usage::UsageTotals;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::bg_ops::LatestJobWorker;
use crate::copy_button::copy_text_button;
use crate::notifications::ToastTone;
use crate::plan_board_panel::format_elapsed_ago;
use crate::review_panel::{
    ButtonStyle, action_pill_sized, empty_card, hairline_container, section_label,
};
use crate::schedules_runner::now_epoch_ms;
use crate::theme::SeltPalette;

const INSPECTOR_AUTO_REFRESH_MS: u64 = 900;
const BG_JOB_STRIP_REFRESH_MS: u64 = 2_500;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SubagentInspectorMode {
    #[default]
    List,
    Detail,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InspectorSection {
    Subagents,
    BgJobs,
    Verify,
    ChildSessions,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InspectorItemKind {
    BackgroundSubagent {
        summary: SubagentInspectSummary,
        parent_title: String,
        has_pending_approval: bool,
    },
    ExternalSubagent {
        terminal_id: String,
        parent_title: String,
        cli_label: String,
        subagent_id: String,
        agent_type: Option<String>,
        description: Option<String>,
        transcript_path: Option<PathBuf>,
    },
    BgJob {
        summary: BgJobSummary,
        parent_title: String,
    },
    VerifyRun {
        terminal_id: String,
        generation: u64,
        parent_title: String,
        info: VerifyInfo,
    },
    ChildSession {
        terminal_id: String,
        session_id: Option<String>,
        title: String,
        cli_label: String,
        cli_id: Option<String>,
        model: Option<String>,
        busy: bool,
        exited: bool,
        standby: bool,
        waiting_on_tasks: Vec<String>,
        blocked_reason: Option<String>,
        review_tasks: Vec<String>,
        scheduled_title: Option<String>,
        active_bg_jobs: usize,
        is_direct_child: bool,
        is_parent: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InspectorItem {
    pub(crate) key: String,
    pub(crate) kind: InspectorItemKind,
}

impl InspectorItem {
    pub(crate) fn is_active(&self) -> bool {
        match &self.kind {
            InspectorItemKind::BackgroundSubagent { summary, .. } => summary.status.is_active(),
            InspectorItemKind::ExternalSubagent { .. } => true,
            InspectorItemKind::BgJob { summary, .. } => summary.manifest.status.is_active(),
            InspectorItemKind::VerifyRun { info, .. } => info.state == VerifyState::Running,
            InspectorItemKind::ChildSession { busy, exited, .. } => *busy && !*exited,
        }
    }

    fn section(&self) -> InspectorSection {
        match self.kind {
            InspectorItemKind::BackgroundSubagent { .. }
            | InspectorItemKind::ExternalSubagent { .. } => InspectorSection::Subagents,
            InspectorItemKind::BgJob { .. } => InspectorSection::BgJobs,
            InspectorItemKind::VerifyRun { .. } => InspectorSection::Verify,
            InspectorItemKind::ChildSession { .. } => InspectorSection::ChildSessions,
        }
    }

    pub(crate) fn live_tab_id(&self) -> Option<&str> {
        match &self.kind {
            InspectorItemKind::ChildSession { terminal_id, .. }
            | InspectorItemKind::ExternalSubagent { terminal_id, .. } => Some(terminal_id.as_str()),
            InspectorItemKind::BackgroundSubagent { .. }
            | InspectorItemKind::BgJob { .. }
            | InspectorItemKind::VerifyRun { .. } => None,
        }
    }

    pub(crate) fn verify_tab_id(&self) -> Option<&str> {
        match &self.kind {
            InspectorItemKind::VerifyRun { terminal_id, .. } => Some(terminal_id.as_str()),
            _ => None,
        }
    }

    fn can_stop(&self, stop_requested: &BTreeSet<String>) -> bool {
        match &self.kind {
            InspectorItemKind::BackgroundSubagent { summary, .. } => summary.status.is_active(),
            InspectorItemKind::BgJob { summary, .. } => {
                summary.manifest.status.is_active() && !stop_requested.contains(&self.key)
            }
            InspectorItemKind::VerifyRun { info, .. } => info.state == VerifyState::Running,
            InspectorItemKind::ExternalSubagent { .. } | InspectorItemKind::ChildSession { .. } => {
                false
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InspectorDetailPayload {
    Subagent(Box<SubagentInspectDetail>),
    BgJob(Box<BgJobDetail>),
    Verify {
        info: Box<VerifyInfo>,
        lines: Vec<String>,
        raw_text: String,
    },
    Transcript {
        header: String,
        lines: Vec<String>,
        raw_text: String,
    },
}

struct InspectorListJob {
    generation: u64,
    events_dir: PathBuf,
    allowed_tids: BTreeSet<String>,
    redactor: SecretRedactor,
}

struct InspectorListResult {
    generation: u64,
    allowed_tids: BTreeSet<String>,
    runs: Vec<SubagentInspectSummary>,
    bg_jobs: Vec<BgJobSummary>,
}

struct BgJobsProbeJob {
    generation: u64,
    events_dir: PathBuf,
    terminal_id: String,
}

struct BgJobsProbeResult {
    generation: u64,
    terminal_id: String,
    active_count: usize,
}

enum InspectorDetailJob {
    Subagent {
        generation: u64,
        item_key: String,
        events_dir: PathBuf,
        parent_tid: String,
        run_id: String,
        redactor: SecretRedactor,
    },
    BgJob {
        generation: u64,
        item_key: String,
        events_dir: PathBuf,
        terminal_id: String,
        job_id: String,
        redactor: SecretRedactor,
    },
    AgentSession {
        generation: u64,
        item_key: String,
        data_dir: PathBuf,
        project_key: String,
        is_worldline: bool,
        session_file: Option<PathBuf>,
        session_id: String,
        title: String,
        vt_fallback: String,
        redactor: SecretRedactor,
    },
    ExternalSession {
        generation: u64,
        item_key: String,
        cli_kind: Option<ExternalCli>,
        cli_label: String,
        session_label: String,
        transcript_path: Option<PathBuf>,
        vt_snapshot: String,
        data_dir: PathBuf,
        redactor: SecretRedactor,
    },
}

struct InspectorDetailResult {
    generation: u64,
    item_key: String,
    result: Result<InspectorDetailPayload, String>,
}

fn redact_subagent_summary(
    mut summary: SubagentInspectSummary,
    redactor: &SecretRedactor,
) -> SubagentInspectSummary {
    summary.task = redactor.redact_str(&summary.task);
    for path in &mut summary.paths {
        *path = redactor.redact_str(path);
    }
    if let Some(ref act) = summary.latest_activity {
        summary.latest_activity = Some(redactor.redact_str(act));
    }
    if let Some(ref err) = summary.error {
        summary.error = Some(redactor.redact_str(err));
    }
    summary
}

fn redact_bg_job_summary(mut summary: BgJobSummary, redactor: &SecretRedactor) -> BgJobSummary {
    summary.manifest.command = redactor.redact_str(&summary.manifest.command);
    summary.manifest.cwd = redactor.redact_str(&summary.manifest.cwd);
    if let Some(ref out) = summary.latest_output {
        summary.latest_output = Some(redactor.redact_str(out));
    }
    summary
}

fn run_inspector_list_job(job: InspectorListJob) -> InspectorListResult {
    let runs = list_subagent_runs_for_terminals(&job.events_dir, Some(&job.allowed_tids))
        .into_iter()
        .map(|s| redact_subagent_summary(s, &job.redactor))
        .collect();
    let bg_jobs = list_bg_jobs_for_terminals(&job.events_dir, Some(&job.allowed_tids))
        .into_iter()
        .map(|b| redact_bg_job_summary(b, &job.redactor))
        .collect();
    InspectorListResult {
        generation: job.generation,
        allowed_tids: job.allowed_tids,
        runs,
        bg_jobs,
    }
}

fn run_bg_jobs_probe_job(job: BgJobsProbeJob) -> BgJobsProbeResult {
    let mut set = BTreeSet::new();
    set.insert(job.terminal_id.clone());
    let active_count = list_bg_jobs_for_terminals(&job.events_dir, Some(&set))
        .into_iter()
        .filter(|j| j.manifest.status.is_active())
        .count();
    BgJobsProbeResult {
        generation: job.generation,
        terminal_id: job.terminal_id,
        active_count,
    }
}

fn redact_bg_job_detail(mut detail: BgJobDetail, redactor: &SecretRedactor) -> BgJobDetail {
    detail.summary = redact_bg_job_summary(detail.summary, redactor);
    detail.output = redactor.redact_str(&detail.output);
    if let Some(ref lp) = detail.log_path {
        detail.log_path = Some(redactor.redact_str(lp));
    }
    detail
}

fn redact_verify_info(mut info: VerifyInfo, redactor: &SecretRedactor) -> VerifyInfo {
    if let Some(ref cmd) = info.command {
        info.command = Some(redactor.redact_str(cmd));
    }
    if let Some(ref summary) = info.summary {
        info.summary = Some(redactor.redact_str(summary));
    }
    if let Some(ref reason) = info.stale_reason {
        info.stale_reason = Some(redactor.redact_str(reason));
    }
    info
}

fn redact_subagent_detail(
    mut detail: SubagentInspectDetail,
    redactor: &SecretRedactor,
) -> SubagentInspectDetail {
    detail.brief = redactor.redact_str(&detail.brief);
    detail.summary = redact_subagent_summary(detail.summary, redactor);
    for path in &mut detail.touched {
        *path = redactor.redact_str(path);
    }
    if let Some(ref res) = detail.result {
        detail.result = Some(redactor.redact_str(res));
    }
    if let Some(ref err) = detail.error {
        detail.error = Some(redactor.redact_str(err));
    }
    for ev in &mut detail.events {
        ev.label = redactor.redact_str(&ev.label);
        ev.detail = redactor.redact_str(&ev.detail);
    }
    detail
}

fn run_inspector_detail_job(job: InspectorDetailJob) -> InspectorDetailResult {
    match job {
        InspectorDetailJob::Subagent {
            generation,
            item_key,
            events_dir,
            parent_tid,
            run_id,
            redactor,
        } => {
            let result = load_subagent_detail(&events_dir, &parent_tid, &run_id)
                .map(|d| {
                    InspectorDetailPayload::Subagent(Box::new(redact_subagent_detail(d, &redactor)))
                })
                .map_err(|err| redactor.redact_str(&err));
            InspectorDetailResult {
                generation,
                item_key,
                result,
            }
        }
        InspectorDetailJob::BgJob {
            generation,
            item_key,
            events_dir,
            terminal_id,
            job_id,
            redactor,
        } => {
            let result = load_bg_job_detail(&events_dir, &terminal_id, &job_id)
                .map(|d| {
                    InspectorDetailPayload::BgJob(Box::new(redact_bg_job_detail(d, &redactor)))
                })
                .map_err(|err| redactor.redact_str(&err));
            InspectorDetailResult {
                generation,
                item_key,
                result,
            }
        }
        InspectorDetailJob::AgentSession {
            generation,
            item_key,
            data_dir,
            project_key,
            is_worldline,
            session_file,
            session_id,
            title,
            vt_fallback,
            redactor,
        } => {
            let safe_title = redactor.redact_str(&title);
            let default_sessions_root =
                crate::commands::resolve_sessions_root_for_project(&data_dir, &project_key);
            let explicit_root = session_file.as_deref().and_then(|p| {
                if session_id.trim().is_empty()
                    || p.components().any(|c| matches!(c, Component::ParentDir))
                {
                    return None;
                }
                let file_name = p.file_name().and_then(|n| n.to_str())?;
                let flat_name = format!("{session_id}.jsonl");
                let candidate = if file_name == "session.jsonl"
                    && p.parent()
                        .and_then(|parent| parent.file_name())
                        .and_then(|n| n.to_str())
                        == Some("current")
                    && p.parent()
                        .and_then(|parent| parent.parent())
                        .and_then(|bundle| bundle.file_name())
                        .and_then(|n| n.to_str())
                        == Some(session_id.as_str())
                {
                    p.parent()?.parent()?.parent().map(PathBuf::from)?
                } else if file_name == flat_name {
                    p.parent().map(PathBuf::from)?
                } else {
                    return None;
                };
                let canon_data = std::fs::canonicalize(&data_dir).ok()?;
                let canon_cand = std::fs::canonicalize(&candidate).ok()?;
                if !canon_cand.starts_with(&canon_data) {
                    return None;
                }
                if !is_worldline {
                    let canon_default = std::fs::canonicalize(&default_sessions_root).ok()?;
                    if canon_cand != canon_default {
                        return None;
                    }
                }
                Some(canon_cand)
            });
            let read_res = explicit_root
                .as_deref()
                .and_then(|root| {
                    selt_agent::tools::sessions::read_project_session(
                        root,
                        &session_id,
                        None,
                        Some(30),
                        true,
                    )
                    .ok()
                })
                .map(Ok)
                .unwrap_or_else(|| {
                    selt_agent::tools::sessions::read_project_session(
                        &default_sessions_root,
                        &session_id,
                        None,
                        Some(30),
                        true,
                    )
                });
            let result = match read_res {
                Ok(out) => {
                    let text = redactor.redact_str(&out.text);
                    let lines: Vec<String> = text.lines().map(ToString::to_string).collect();
                    Ok(InspectorDetailPayload::Transcript {
                        header: format!("{safe_title} · {} messages", out.total_messages),
                        lines,
                        raw_text: text,
                    })
                }
                Err(_) if !vt_fallback.trim().is_empty() => {
                    let text = redactor.redact_str(&vt_fallback);
                    let lines: Vec<String> = text.lines().map(ToString::to_string).collect();
                    Ok(InspectorDetailPayload::Transcript {
                        header: format!("{safe_title} · live terminal"),
                        lines,
                        raw_text: text,
                    })
                }
                Err(err) => Err(redactor.redact_str(&err)),
            };
            InspectorDetailResult {
                generation,
                item_key,
                result,
            }
        }
        InspectorDetailJob::ExternalSession {
            generation,
            item_key,
            cli_kind,
            cli_label,
            session_label,
            transcript_path,
            vt_snapshot,
            data_dir,
            redactor,
        } => {
            #[cfg_attr(not(test), allow(unused_mut))]
            let mut allowed_roots = cli_kind
                .map(allowed_transcript_roots_for_cli)
                .unwrap_or_default();
            #[cfg(test)]
            allowed_roots.push(data_dir);
            #[cfg(not(test))]
            let _ = data_dir;
            let out = transcript_path
                .as_deref()
                .and_then(|p| {
                    read_external_transcript_session(
                        p,
                        &allowed_roots,
                        &session_label,
                        &cli_label,
                        None,
                        Some(30),
                        true,
                        |s| redactor.redact_str(s),
                    )
                    .ok()
                })
                .filter(|o| o.total_messages > 0)
                .unwrap_or_else(|| {
                    let redacted_vt = redactor.redact_str(&vt_snapshot);
                    format_vt_fallback_session_read(&session_label, &cli_label, &redacted_vt)
                });
            let lines: Vec<String> = out.text.lines().map(ToString::to_string).collect();
            InspectorDetailResult {
                generation,
                item_key,
                result: Ok(InspectorDetailPayload::Transcript {
                    header: format!("{cli_label} · {}", out.source),
                    lines,
                    raw_text: out.text,
                }),
            }
        }
    }
}

pub(crate) struct SubagentInspectorState {
    pub(crate) open: bool,
    pub(crate) mode: SubagentInspectorMode,
    pub(crate) origin_pane: ActivePane,
    pub(crate) items: Vec<InspectorItem>,
    pub(crate) cached_runs: Vec<SubagentInspectSummary>,
    pub(crate) cached_bg_jobs: Vec<BgJobSummary>,
    pub(crate) active_bg_jobs_by_tid: BTreeMap<String, usize>,
    pub(crate) stop_requested_bg_keys: BTreeSet<String>,
    pub(crate) selected: usize,
    pub(crate) user_navigated: bool,
    pub(crate) list_loading: bool,
    pub(crate) detail_item_key: Option<String>,
    pub(crate) detail_item_snapshot: Option<InspectorItem>,
    pub(crate) detail: Option<InspectorDetailPayload>,
    pub(crate) detail_loading: bool,
    pub(crate) detail_error: Option<String>,
    pub(crate) detail_line_cursor: usize,
    pub(crate) detail_follow: bool,
    pending_detail_scroll_line: Option<usize>,
    pub(crate) last_refresh_at: Option<Instant>,
    bg_jobs_probe_loading: bool,
    bg_jobs_probe_gen: u64,
    last_bg_jobs_probe_at: Option<Instant>,
    list_gen: u64,
    detail_gen: u64,
    list_worker: LatestJobWorker<InspectorListJob, InspectorListResult>,
    detail_worker: LatestJobWorker<InspectorDetailJob, InspectorDetailResult>,
    bg_jobs_probe_worker: LatestJobWorker<BgJobsProbeJob, BgJobsProbeResult>,
}

impl Default for SubagentInspectorState {
    fn default() -> Self {
        Self {
            open: false,
            mode: SubagentInspectorMode::List,
            origin_pane: ActivePane::Terminal,
            items: Vec::new(),
            cached_runs: Vec::new(),
            cached_bg_jobs: Vec::new(),
            active_bg_jobs_by_tid: BTreeMap::new(),
            stop_requested_bg_keys: BTreeSet::new(),
            selected: 0,
            user_navigated: false,
            list_loading: false,
            detail_item_key: None,
            detail_item_snapshot: None,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_line_cursor: 0,
            detail_follow: false,
            pending_detail_scroll_line: None,
            last_refresh_at: None,
            bg_jobs_probe_loading: false,
            bg_jobs_probe_gen: 0,
            last_bg_jobs_probe_at: None,
            list_gen: 0,
            detail_gen: 0,
            list_worker: LatestJobWorker::new("selt-subagent-list", run_inspector_list_job),
            detail_worker: LatestJobWorker::new("selt-subagent-detail", run_inspector_detail_job),
            bg_jobs_probe_worker: LatestJobWorker::new("selt-bg-jobs-probe", run_bg_jobs_probe_job),
        }
    }
}

impl SubagentInspectorState {
    pub(crate) fn open_fresh(&mut self, origin: ActivePane) {
        self.close();
        self.open = true;
        self.origin_pane = origin;
    }

    pub(crate) fn close(&mut self) {
        self.open = false;
        self.mode = SubagentInspectorMode::List;
        self.user_navigated = false;
        self.list_loading = false;
        self.detail_loading = false;
        self.items.clear();
        self.cached_runs.clear();
        self.cached_bg_jobs.clear();
        self.stop_requested_bg_keys.clear();
        self.selected = 0;
        self.detail_item_key = None;
        self.detail_item_snapshot = None;
        self.detail = None;
        self.detail_error = None;
        self.detail_line_cursor = 0;
        self.detail_follow = false;
        self.pending_detail_scroll_line = None;
        self.last_refresh_at = None;
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.list_worker.cancel();
        self.detail_worker.cancel();
    }

    pub(crate) fn active_bg_job_count_for(&self, terminal_id: &str) -> usize {
        self.active_bg_jobs_by_tid
            .get(terminal_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn remove_terminal_bg_job_count(&mut self, terminal_id: &str) {
        self.active_bg_jobs_by_tid.remove(terminal_id);
        self.bg_jobs_probe_gen = self.bg_jobs_probe_gen.wrapping_add(1);
        self.bg_jobs_probe_loading = false;
        self.bg_jobs_probe_worker.cancel();
    }

    pub(crate) fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.user_navigated = true;
        self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
    }

    pub(crate) fn select_first(&mut self) {
        self.user_navigated = true;
        self.selected = 0;
    }

    pub(crate) fn select_last(&mut self) {
        self.user_navigated = true;
        self.selected = self.items.len().saturating_sub(1);
    }

    pub(crate) fn selected_item(&self) -> Option<&InspectorItem> {
        self.items.get(self.selected)
    }

    pub(crate) fn detail_item_index(&self) -> Option<usize> {
        let key = self.detail_item_key.as_deref()?;
        self.items.iter().position(|it| it.key == key)
    }

    pub(crate) fn detail_item(&self) -> Option<&InspectorItem> {
        self.detail_item_index().and_then(|idx| self.items.get(idx))
    }

    fn detail_line_count(&self) -> usize {
        match &self.detail {
            Some(InspectorDetailPayload::Subagent(d)) => {
                // Task block + events + optional result/error cards.
                1 + d.events.len()
                    + usize::from(d.result.is_some())
                    + usize::from(d.error.is_some())
            }
            Some(InspectorDetailPayload::BgJob(d)) => 1 + d.output.lines().count().max(1),
            Some(InspectorDetailPayload::Verify { lines, .. })
            | Some(InspectorDetailPayload::Transcript { lines, .. }) => lines.len().max(1),
            None => 0,
        }
    }
}

fn restore_inspector_focus(state: &mut AppState, origin: ActivePane, tx: &mut Tx) {
    match origin {
        ActivePane::Shell if state.right_pane == RightPane::Shell && !state.terminal_fullscreen => {
            state.active_pane = ActivePane::Shell;
            tx.focus_when_shown("shell-terminal-viewport", false);
        }
        ActivePane::Preview
            if state.right_pane == RightPane::Preview && !state.terminal_fullscreen =>
        {
            state.active_pane = ActivePane::Preview;
            tx.focus_when_shown("preview-canvas", false);
        }
        ActivePane::Editor if !state.terminal_fullscreen => match state.right_pane {
            RightPane::Editor => {
                state.active_pane = ActivePane::Editor;
                let key = match state.editor.active_tab().map(|t| &t.content) {
                    Some(EditorContent::Code {
                        show_diff: true, ..
                    }) => "editor-diff",
                    Some(EditorContent::Image { .. }) => "editor-image-view",
                    Some(EditorContent::Pdf { .. }) => "editor-pdf-view",
                    _ => "editor-code-view",
                };
                tx.focus_when_shown(key, false);
            }
            RightPane::None | RightPane::Shell | RightPane::Preview => {
                state.focus_terminal_if_visible(tx);
            }
            RightPane::Review
            | RightPane::Checks
            | RightPane::Worldlines
            | RightPane::PlanBoard
            | RightPane::Schedules => {
                state.active_pane = ActivePane::Editor;
            }
        },
        _ => {
            state.focus_terminal_if_visible(tx);
        }
    }
}

pub(crate) fn close_inspector_and_restore_focus(state: &mut AppState, tx: &mut Tx) {
    let origin = state.subagent_inspector.origin_pane;
    state.subagent_inspector.close();
    if std::mem::take(&mut state.subagent_inspector_wake_armed) {
        tx.cancel_wake(rune::WakeKey::new(8));
    }
    if state.active_modal == ActiveModal::SubagentInspector {
        state.active_modal = ActiveModal::None;
    }
    restore_inspector_focus(state, origin, tx);
}

fn scoped_terminal_ids(state: &AppState) -> (String, Option<String>, bool, BTreeSet<String>) {
    let active_proj = state.active_project_key();
    let active_tid = state.terminals.active_tab().map(|t| t.id.clone());
    let active_is_worldline = active_tid
        .as_deref()
        .is_some_and(|tid| state.worldlines.is_candidate_terminal(tid));
    let mut allowed_tids = BTreeSet::new();
    if active_is_worldline {
        if let Some(ref tid) = active_tid {
            allowed_tids.insert(tid.clone());
        }
    } else {
        for tab in &state.terminals.tabs {
            if tab.project_key == active_proj && !state.worldlines.is_candidate_terminal(&tab.id) {
                allowed_tids.insert(tab.id.clone());
            }
        }
    }
    (active_proj, active_tid, active_is_worldline, allowed_tids)
}

fn rebuild_inspector_items(state: &mut AppState) {
    let preserve_selection = state.subagent_inspector.user_navigated
        || state.subagent_inspector.mode == SubagentInspectorMode::Detail;
    let prev_key = if state.subagent_inspector.mode == SubagentInspectorMode::Detail {
        state
            .subagent_inspector
            .detail_item_key
            .clone()
            .or_else(|| {
                state
                    .subagent_inspector
                    .selected_item()
                    .map(|i| i.key.clone())
            })
    } else if preserve_selection {
        state
            .subagent_inspector
            .selected_item()
            .map(|i| i.key.clone())
    } else {
        None
    };
    let (active_proj, active_tid, active_is_worldline, allowed_tids) = scoped_terminal_ids(state);
    let active_parent_tid = state
        .terminals
        .active_tab()
        .and_then(|t| t.handoff_parent.as_ref().map(|p| p.terminal_id.clone()));

    let mut subagent_items: Vec<InspectorItem> = Vec::new();
    for run in &state.subagent_inspector.cached_runs {
        if !allowed_tids.contains(&run.parent_terminal_id) {
            continue;
        }
        let parent_title = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == run.parent_terminal_id)
            .map(|t| state.secret_vault.redact_str(&t.title))
            .unwrap_or_else(|| "Agent".to_string());
        let has_pending_approval = state
            .plan_board_ui
            .pending_approvals
            .iter()
            .any(|r| r.parent_terminal_id == run.parent_terminal_id && r.run_id == run.run_id);
        subagent_items.push(InspectorItem {
            key: format!("sub-{}-{}", run.parent_terminal_id, run.run_id),
            kind: InspectorItemKind::BackgroundSubagent {
                summary: run.clone(),
                parent_title,
                has_pending_approval,
            },
        });
    }

    // External CLI internal subagents from live SubagentStart hooks.
    for tab in &state.terminals.tabs {
        if !allowed_tids.contains(&tab.id)
            || tab.exited_code.is_some()
            || tab.active_subagent_ids.is_empty()
        {
            continue;
        }
        let cli_label = match &tab.kind {
            TerminalTabKind::ExternalCli { label, .. } => label.clone(),
            _ => "Agent".to_string(),
        };
        let parent_title = state.secret_vault.redact_str(&tab.title);
        let mut ids: Vec<&String> = tab.active_subagent_ids.iter().collect();
        ids.sort();
        for sub_id in ids {
            let meta = tab.active_subagent_meta.get(sub_id);
            let agent_type = meta
                .and_then(|m| m.agent_type.as_deref())
                .map(|s| state.secret_vault.redact_str(s));
            let description = meta
                .and_then(|m| m.description.as_deref())
                .map(|s| state.secret_vault.redact_str(s));
            let transcript_path = meta.and_then(|m| m.transcript_path.clone());
            let display_id = if sub_id == "__anon__" {
                agent_type
                    .clone()
                    .unwrap_or_else(|| "background subagent".to_string())
            } else {
                state.secret_vault.redact_str(sub_id)
            };
            subagent_items.push(InspectorItem {
                key: format!("extsub-{}-{}", tab.id, sub_id),
                kind: InspectorItemKind::ExternalSubagent {
                    terminal_id: tab.id.clone(),
                    parent_title: parent_title.clone(),
                    cli_label: cli_label.clone(),
                    subagent_id: display_id,
                    agent_type,
                    description,
                    transcript_path,
                },
            });
        }
    }

    // Sort: pending approvals first, then active terminal's active runs & external subagents,
    // then other active runs, then finished runs ordered by newest created_at.
    subagent_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::BackgroundSubagent {
                summary,
                has_pending_approval,
                ..
            } => (
                usize::from(!*has_pending_approval),
                usize::from(!summary.status.is_active()),
                usize::from(active_tid.as_deref() != Some(summary.parent_terminal_id.as_str())),
                0usize,
                std::cmp::Reverse(summary.created_at),
                it.key.as_str(),
            ),
            InspectorItemKind::ExternalSubagent { terminal_id, .. } => (
                1usize,
                0usize,
                usize::from(active_tid.as_deref() != Some(terminal_id.as_str())),
                1usize,
                std::cmp::Reverse(0),
                it.key.as_str(),
            ),
            _ => (1, 2, 1, 2, std::cmp::Reverse(0), it.key.as_str()),
        };
        rank(a).cmp(&rank(b))
    });

    // Background shell commands (`bash(background=true)`) scoped to `allowed_tids`.
    let mut live_bg_keys: BTreeSet<String> = BTreeSet::new();
    let mut bg_job_items: Vec<InspectorItem> = Vec::new();
    for job in &state.subagent_inspector.cached_bg_jobs {
        if !allowed_tids.contains(&job.manifest.terminal_id) {
            continue;
        }
        let key = format!("bg-{}-{}", job.manifest.terminal_id, job.manifest.job_id);
        if job.manifest.status.is_active() {
            live_bg_keys.insert(key.clone());
        }
        let parent_title = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == job.manifest.terminal_id)
            .map(|t| state.secret_vault.redact_str(&t.title))
            .unwrap_or_else(|| "Agent".to_string());
        bg_job_items.push(InspectorItem {
            key,
            kind: InspectorItemKind::BgJob {
                summary: job.clone(),
                parent_title,
            },
        });
    }
    state
        .subagent_inspector
        .stop_requested_bg_keys
        .retain(|k| live_bg_keys.contains(k));
    bg_job_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::BgJob { summary, .. } => (
                usize::from(!summary.manifest.status.is_active()),
                usize::from(active_tid.as_deref() != Some(summary.manifest.terminal_id.as_str())),
                std::cmp::Reverse(summary.manifest.started_at),
                std::cmp::Reverse(bg_job_number(&summary.manifest.job_id)),
                it.key.as_str(),
            ),
            _ => (
                1,
                1,
                std::cmp::Reverse(0),
                std::cmp::Reverse(0),
                it.key.as_str(),
            ),
        };
        rank(a).cmp(&rank(b))
    });

    // Active or recent Verify runs scoped to `allowed_tids`.
    let redactor = state.secret_vault.redactor();
    let mut verify_items: Vec<InspectorItem> = Vec::new();
    for tab in &state.terminals.tabs {
        if !allowed_tids.contains(&tab.id) {
            continue;
        }
        let info = state.verify.info_for(&tab.id);
        if info.state == VerifyState::Untested {
            continue;
        }
        verify_items.push(InspectorItem {
            key: format!("verify-{}", tab.id),
            kind: InspectorItemKind::VerifyRun {
                terminal_id: tab.id.clone(),
                generation: tab.generation,
                parent_title: redactor.redact_str(&tab.title),
                info: redact_verify_info(info, &redactor),
            },
        });
    }
    verify_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::VerifyRun {
                terminal_id, info, ..
            } => (
                usize::from(info.state != VerifyState::Running),
                usize::from(active_tid.as_deref() != Some(terminal_id.as_str())),
                usize::from(!matches!(
                    info.state,
                    VerifyState::Fail | VerifyState::Timeout
                )),
                it.key.as_str(),
            ),
            _ => (1, 1, 1, it.key.as_str()),
        };
        rank(a).cmp(&rank(b))
    });

    // Delegated child & sibling CLI / Agent tabs within the active project & Worldline scope.
    let project_tasks = if active_is_worldline {
        &[][..]
    } else {
        state.tasks_for_project(&active_proj)
    };
    let mut session_items: Vec<InspectorItem> = Vec::new();
    for tab in &state.terminals.tabs {
        if !allowed_tids.contains(&tab.id) {
            continue;
        }
        if active_tid.as_deref() == Some(tab.id.as_str()) {
            continue;
        }
        let (cli_label, cli_id, session_id) = match &tab.kind {
            TerminalTabKind::Agent { session_id, .. } => {
                ("Agent".to_string(), None, session_id.clone())
            }
            TerminalTabKind::ExternalCli {
                id,
                label,
                session_id,
                ..
            } => (label.clone(), Some(id.clone()), session_id.clone()),
            TerminalTabKind::Shell { .. } => continue,
        };
        let act = state.terminals.activity.activity_for(&tab.id);
        let busy = act.is_some_and(|a| a.run_active);
        let model = act.and_then(|a| a.model.clone());
        let exited = tab.exited_code.is_some();
        let is_direct_child = active_tid.as_deref().is_some()
            && tab.handoff_parent.as_ref().map(|p| p.terminal_id.as_str()) == active_tid.as_deref();
        let is_parent = active_parent_tid.as_deref() == Some(tab.id.as_str());
        let board_entry = if active_is_worldline {
            None
        } else {
            state
                .plan_board_ui
                .board_sessions
                .iter()
                .find(|s| s.project_key == active_proj && s.terminal_id == tab.id)
        };
        let waiting_on_tasks: Vec<String> = board_entry
            .map(|s| {
                s.waiting_on_tasks
                    .iter()
                    .map(|id| redactor.redact_str(id))
                    .collect()
            })
            .unwrap_or_default();
        let standby = !exited
            && board_entry.is_some_and(|s| {
                s.status == BoardSessionStatus::StandBy || !s.waiting_on_tasks.is_empty()
            });
        let blocked_reason = if exited {
            None
        } else {
            project_tasks
                .iter()
                .find(|t| {
                    t.owner_terminal_id.as_deref() == Some(tab.id.as_str())
                        && t.state != PlanTaskState::Done
                        && t.blocked_reason.is_some()
                })
                .and_then(|t| t.blocked_reason.as_deref())
                .map(|r| redactor.redact_str(r))
        };
        let review_tasks: Vec<String> = project_tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| {
                t.reviewer_terminal_id.as_deref() == Some(tab.id.as_str())
                    && t.state != PlanTaskState::Done
            })
            .map(|(idx, t)| {
                let id =
                    t.id.as_deref()
                        .map(|raw| redactor.redact_str(raw))
                        .unwrap_or_else(|| format!("T{}", idx + 1));
                if t.review_round > 1 {
                    format!("Review {id} R{}", t.review_round)
                } else {
                    format!("Review {id}")
                }
            })
            .collect();
        let scheduled_title = if active_is_worldline {
            None
        } else {
            state
                .schedules_ui
                .store
                .tasks()
                .iter()
                .find(|t| {
                    t.project_key == active_proj
                        && t.last_run_terminal_id.as_deref() == Some(tab.id.as_str())
                })
                .map(|t| redactor.redact_str(&t.title))
        };
        let active_bg_jobs = state
            .subagent_inspector
            .cached_bg_jobs
            .iter()
            .filter(|j| j.manifest.terminal_id == tab.id && j.manifest.status.is_active())
            .count();
        session_items.push(InspectorItem {
            key: format!("tab-{}", tab.id),
            kind: InspectorItemKind::ChildSession {
                terminal_id: tab.id.clone(),
                session_id,
                title: redactor.redact_str(&tab.title),
                cli_label,
                cli_id,
                model,
                busy,
                exited,
                standby,
                waiting_on_tasks,
                blocked_reason,
                review_tasks,
                scheduled_title,
                active_bg_jobs,
                is_direct_child,
                is_parent,
            },
        });
    }
    session_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::ChildSession {
                is_direct_child,
                review_tasks,
                blocked_reason,
                standby,
                busy,
                exited,
                title,
                ..
            } => (
                usize::from(!*is_direct_child && review_tasks.is_empty()),
                usize::from(*exited),
                usize::from(blocked_reason.is_none()),
                usize::from(!(*busy || *standby)),
                title.clone(),
            ),
            _ => (1, 1, 1, 1, String::new()),
        };
        rank(a).cmp(&rank(b))
    });

    let mut all = Vec::with_capacity(
        subagent_items.len() + bg_job_items.len() + verify_items.len() + session_items.len(),
    );
    all.extend(subagent_items);
    all.extend(bg_job_items);
    all.extend(verify_items);
    all.extend(session_items);

    state.subagent_inspector.items = all;
    if let Some(key) = prev_key
        && let Some(pos) = state
            .subagent_inspector
            .items
            .iter()
            .position(|it| it.key == key)
    {
        state.subagent_inspector.selected = pos;
        if state.subagent_inspector.mode == SubagentInspectorMode::Detail
            && state.subagent_inspector.detail_item_key.as_deref() == Some(key.as_str())
        {
            state.subagent_inspector.detail_item_snapshot =
                state.subagent_inspector.items.get(pos).cloned();
        }
    } else if state.subagent_inspector.items.is_empty() {
        state.subagent_inspector.selected = 0;
    } else {
        state.subagent_inspector.selected = state
            .subagent_inspector
            .selected
            .min(state.subagent_inspector.items.len() - 1);
    }
}

fn sync_bg_job_counts_from_list(
    inspector: &mut SubagentInspectorState,
    live_tids: &BTreeSet<String>,
    scanned_tids: &BTreeSet<String>,
    bg_jobs: &[BgJobSummary],
) {
    for tid in scanned_tids {
        inspector.active_bg_jobs_by_tid.remove(tid);
    }
    for job in bg_jobs {
        if job.manifest.status.is_active() && live_tids.contains(&job.manifest.terminal_id) {
            *inspector
                .active_bg_jobs_by_tid
                .entry(job.manifest.terminal_id.clone())
                .or_insert(0) += 1;
        }
    }
}

pub(crate) fn refresh_active_bg_job_counts(state: &mut AppState) {
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        state.subagent_inspector.bg_jobs_probe_loading = false;
        return;
    };
    let Some(active_tid) = state.terminals.active_tab().map(|t| t.id.clone()) else {
        state.subagent_inspector.bg_jobs_probe_loading = false;
        return;
    };
    state.subagent_inspector.last_bg_jobs_probe_at = Some(Instant::now());
    state.subagent_inspector.bg_jobs_probe_gen =
        state.subagent_inspector.bg_jobs_probe_gen.wrapping_add(1);
    let job = BgJobsProbeJob {
        generation: state.subagent_inspector.bg_jobs_probe_gen,
        events_dir,
        terminal_id: active_tid,
    };
    if let Some(wake) = state.bg_wake.clone() {
        state.subagent_inspector.bg_jobs_probe_loading = true;
        if !state
            .subagent_inspector
            .bg_jobs_probe_worker
            .submit(job, wake)
        {
            state.subagent_inspector.bg_jobs_probe_loading = false;
        }
    } else {
        let res = run_bg_jobs_probe_job(job);
        if res.active_count > 0 {
            state
                .subagent_inspector
                .active_bg_jobs_by_tid
                .insert(res.terminal_id, res.active_count);
        } else {
            state
                .subagent_inspector
                .active_bg_jobs_by_tid
                .remove(&res.terminal_id);
        }
        state.subagent_inspector.bg_jobs_probe_loading = false;
    }
}

pub(crate) fn refresh_inspector_list(state: &mut AppState) {
    state.subagent_inspector.last_refresh_at = Some(Instant::now());
    rebuild_inspector_items(state);
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        state.subagent_inspector.list_loading = false;
        return;
    };
    let (_, _, _, allowed_tids) = scoped_terminal_ids(state);
    state.subagent_inspector.list_gen = state.subagent_inspector.list_gen.wrapping_add(1);
    let job = InspectorListJob {
        generation: state.subagent_inspector.list_gen,
        events_dir,
        allowed_tids,
        redactor: state.secret_vault.redactor(),
    };
    if let Some(wake) = state.bg_wake.clone() {
        state.subagent_inspector.list_loading = true;
        if !state.subagent_inspector.list_worker.submit(job, wake) {
            state.subagent_inspector.list_loading = false;
        }
    } else {
        let res = run_inspector_list_job(job);
        let live_tids: BTreeSet<String> =
            state.terminals.tabs.iter().map(|t| t.id.clone()).collect();
        sync_bg_job_counts_from_list(
            &mut state.subagent_inspector,
            &live_tids,
            &res.allowed_tids,
            &res.bg_jobs,
        );
        state.subagent_inspector.cached_runs = res.runs;
        state.subagent_inspector.cached_bg_jobs = res.bg_jobs;
        state.subagent_inspector.list_loading = false;
        rebuild_inspector_items(state);
    }
}

pub(crate) fn enter_selected_inspector_detail(state: &mut AppState, tx: &mut Tx) {
    let Some(item) = state.subagent_inspector.selected_item().cloned() else {
        return;
    };
    state.subagent_inspector.user_navigated = true;
    state.subagent_inspector.mode = SubagentInspectorMode::Detail;
    state.subagent_inspector.detail_item_key = Some(item.key.clone());
    state.subagent_inspector.detail_item_snapshot = Some(item.clone());
    state.subagent_inspector.detail = None;
    state.subagent_inspector.detail_error = None;
    state.subagent_inspector.detail_line_cursor = 0;
    state.subagent_inspector.detail_follow = item.is_active();
    state.subagent_inspector.pending_detail_scroll_line = None;
    load_detail_for_item(state, &item);
    flush_pending_detail_scroll(state, tx);
    tx.focus("subagent-inspector", false);
}

fn return_to_inspector_list(state: &mut AppState, tx: &mut Tx) {
    state.subagent_inspector.mode = SubagentInspectorMode::List;
    state.subagent_inspector.detail_item_key = None;
    state.subagent_inspector.detail_item_snapshot = None;
    state.subagent_inspector.detail = None;
    state.subagent_inspector.detail_error = None;
    state.subagent_inspector.detail_loading = false;
    state.subagent_inspector.detail_line_cursor = 0;
    state.subagent_inspector.detail_follow = false;
    state.subagent_inspector.pending_detail_scroll_line = None;
    state.subagent_inspector.detail_gen = state.subagent_inspector.detail_gen.wrapping_add(1);
    state.subagent_inspector.detail_worker.cancel();
    refresh_inspector_list(state);
    tx.focus("subagent-inspector", false);
    if let Some(item) = state.subagent_inspector.selected_item() {
        tx.scroll_into_view_in(
            "subagent-inspector-list",
            format!("subagent-inspector-item-{}", item.key),
        );
    }
}

fn stop_subagent_from_inspector(
    state: &mut AppState,
    parent_tid: &str,
    run_id: &str,
    created_at: u64,
) {
    let stopped = state.plan_board_ui.subagent_host.kill_run_async(
        parent_tid,
        run_id,
        "stopped by user from inspector",
    );
    state
        .plan_board_ui
        .pending_approvals
        .retain(|r| !(r.parent_terminal_id == parent_tid && r.run_id == run_id));
    if let Some(proj_key) = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == parent_tid)
        .map(|t| t.project_key.clone())
        && !state.worldlines.is_candidate_terminal(parent_tid)
    {
        state.sync_subagent_project_claims(parent_tid, &proj_key);
    }
    if !stopped {
        if let Some(events_dir) = state.terminals.events_dir().cloned() {
            let ptid = parent_tid.to_string();
            let rid = run_id.to_string();
            if let Some(wake) = state.bg_wake.clone() {
                let _ = std::thread::Builder::new()
                    .name("selt-subagent-cancel".into())
                    .spawn(move || {
                        let _ = write_subagent_cancel_marker(&events_dir, &ptid, &rid, created_at);
                        wake();
                    });
            } else {
                let _ = write_subagent_cancel_marker(&events_dir, &ptid, &rid, created_at);
            }
        } else {
            state.push_toast(
                ToastTone::Info,
                format!("Subagent {run_id} has already ended."),
            );
        }
    }
    refresh_inspector_list(state);
    if state.subagent_inspector.mode == SubagentInspectorMode::Detail
        && let Some(item) = state.subagent_inspector.detail_item().cloned()
    {
        load_detail_for_item(state, &item);
    }
}

fn stop_bg_job_from_inspector(
    state: &mut AppState,
    item_key: &str,
    terminal_id: &str,
    job_id: &str,
) {
    if !state
        .subagent_inspector
        .stop_requested_bg_keys
        .insert(item_key.to_string())
    {
        return;
    }
    let Some(events_dir) = state.terminals.events_dir().cloned() else {
        state
            .subagent_inspector
            .stop_requested_bg_keys
            .remove(item_key);
        state.push_toast(
            ToastTone::Info,
            "Background command directory is unavailable.".to_string(),
        );
        return;
    };
    let tid = terminal_id.to_string();
    let jid = job_id.to_string();
    if let Some(wake) = state.bg_wake.clone() {
        if std::thread::Builder::new()
            .name("selt-bg-job-stop".into())
            .spawn(move || {
                let _ = request_bg_job_stop(&events_dir, &tid, &jid);
                wake();
            })
            .is_err()
        {
            state
                .subagent_inspector
                .stop_requested_bg_keys
                .remove(item_key);
            state.push_toast(
                ToastTone::Warning,
                format!("Could not stop background command {job_id}."),
            );
        }
    } else if !request_bg_job_stop(&events_dir, &tid, &jid) {
        state
            .subagent_inspector
            .stop_requested_bg_keys
            .remove(item_key);
        state.push_toast(
            ToastTone::Info,
            format!("Background command {job_id} has already ended."),
        );
    }
    refresh_inspector_list(state);
    if state.subagent_inspector.mode == SubagentInspectorMode::Detail
        && let Some(item) = state.subagent_inspector.detail_item().cloned()
    {
        load_detail_for_item(state, &item);
    }
}

fn cancel_verify_from_inspector(state: &mut AppState, terminal_id: &str) {
    state.verify.cancel_verify(terminal_id);
    refresh_inspector_list(state);
    if state.subagent_inspector.mode == SubagentInspectorMode::Detail
        && let Some(item) = state.subagent_inspector.detail_item().cloned()
    {
        load_detail_for_item(state, &item);
    }
}

fn stop_active_item_from_inspector(state: &mut AppState, item: &InspectorItem) {
    match &item.kind {
        InspectorItemKind::BackgroundSubagent { summary, .. } if summary.status.is_active() => {
            stop_subagent_from_inspector(
                state,
                &summary.parent_terminal_id,
                &summary.run_id,
                summary.created_at,
            );
        }
        InspectorItemKind::BgJob { summary, .. } if summary.manifest.status.is_active() => {
            stop_bg_job_from_inspector(
                state,
                &item.key,
                &summary.manifest.terminal_id,
                &summary.manifest.job_id,
            );
        }
        InspectorItemKind::VerifyRun {
            terminal_id, info, ..
        } if info.state == VerifyState::Running => {
            cancel_verify_from_inspector(state, terminal_id);
        }
        _ => {}
    }
}

fn load_detail_for_item(state: &mut AppState, item: &InspectorItem) {
    state.subagent_inspector.last_refresh_at = Some(Instant::now());
    state.subagent_inspector.detail_gen = state.subagent_inspector.detail_gen.wrapping_add(1);
    let generation = state.subagent_inspector.detail_gen;
    let redactor = state.secret_vault.redactor();
    let active_proj = state.active_project_key();

    let job = match &item.kind {
        InspectorItemKind::BackgroundSubagent { summary, .. } => {
            let Some(events_dir) = state.terminals.events_dir().cloned() else {
                state.subagent_inspector.detail_loading = false;
                state.subagent_inspector.detail_error =
                    Some("Subagent events directory is unavailable.".to_string());
                return;
            };
            InspectorDetailJob::Subagent {
                generation,
                item_key: item.key.clone(),
                events_dir,
                parent_tid: summary.parent_terminal_id.clone(),
                run_id: summary.run_id.clone(),
                redactor,
            }
        }
        InspectorItemKind::BgJob { summary, .. } => {
            let Some(events_dir) = state.terminals.events_dir().cloned() else {
                state.subagent_inspector.detail_loading = false;
                state.subagent_inspector.detail_error =
                    Some("Background command directory is unavailable.".to_string());
                return;
            };
            InspectorDetailJob::BgJob {
                generation,
                item_key: item.key.clone(),
                events_dir,
                terminal_id: summary.manifest.terminal_id.clone(),
                job_id: summary.manifest.job_id.clone(),
                redactor,
            }
        }
        InspectorItemKind::VerifyRun {
            terminal_id,
            generation: tab_gen,
            info,
            ..
        } => {
            let live_info = state.verify.info_for(terminal_id);
            let chosen = if live_info.state != VerifyState::Untested {
                redact_verify_info(live_info, &redactor)
            } else {
                redact_verify_info(info.clone(), &redactor)
            };
            let raw_text = state
                .verify
                .report_for(terminal_id, *tab_gen)
                .map(|r| redactor.redact_str(&r))
                .unwrap_or_else(|| {
                    let mut fallback = vec![format!("State: {}", chosen.state.label())];
                    if let Some(ref cmd) = chosen.command {
                        fallback.push(format!("Command: {cmd}"));
                    }
                    if let Some(ref sum) = chosen.summary {
                        fallback.push(sum.clone());
                    }
                    if let Some(ref stale) = chosen.stale_reason {
                        fallback.push(format!("Outdated: {stale}"));
                    }
                    fallback.join("\n")
                });
            let lines: Vec<String> = raw_text.lines().map(ToString::to_string).collect();
            apply_detail_result(
                state,
                InspectorDetailResult {
                    generation,
                    item_key: item.key.clone(),
                    result: Ok(InspectorDetailPayload::Verify {
                        info: Box::new(chosen),
                        lines,
                        raw_text,
                    }),
                },
            );
            return;
        }
        InspectorItemKind::ExternalSubagent {
            terminal_id,
            cli_label,
            subagent_id,
            transcript_path,
            ..
        } => {
            let Some(tab) = state.terminals.tabs.iter().find(|t| t.id == *terminal_id) else {
                state.subagent_inspector.detail_loading = false;
                state.subagent_inspector.detail_error =
                    Some("Parent terminal tab is no longer open.".to_string());
                return;
            };
            let cli_kind = match &tab.kind {
                TerminalTabKind::ExternalCli { id, .. } => ExternalCli::from_id(id),
                _ => None,
            };
            InspectorDetailJob::ExternalSession {
                generation,
                item_key: item.key.clone(),
                cli_kind,
                cli_label: format!("{cli_label} · {subagent_id}"),
                session_label: subagent_id.clone(),
                transcript_path: transcript_path
                    .clone()
                    .or_else(|| tab.transcript_path.clone()),
                vt_snapshot: tab.emulator.recent_text(200, 24 * 1024),
                data_dir: state.workspace.data_dir().to_path_buf(),
                redactor,
            }
        }
        InspectorItemKind::ChildSession {
            terminal_id,
            session_id,
            title,
            cli_label,
            cli_id,
            ..
        } => {
            let Some(tab) = state.terminals.tabs.iter().find(|t| t.id == *terminal_id) else {
                state.subagent_inspector.detail_loading = false;
                state.subagent_inspector.detail_error =
                    Some("Session tab is no longer open.".to_string());
                return;
            };
            match &tab.kind {
                TerminalTabKind::Agent { session_file, .. } => {
                    let sid = session_id.clone().unwrap_or_default();
                    let need_vt_fallback = sid.trim().is_empty()
                        || state.subagent_inspector.detail.is_none()
                        || matches!(
                            state.subagent_inspector.detail.as_ref(),
                            Some(InspectorDetailPayload::Transcript { header, .. })
                                if header.ends_with("live terminal")
                        );
                    let vt_fallback = if need_vt_fallback {
                        tab.emulator.recent_text(250, 24 * 1024)
                    } else {
                        String::new()
                    };
                    InspectorDetailJob::AgentSession {
                        generation,
                        item_key: item.key.clone(),
                        data_dir: state.workspace.data_dir().to_path_buf(),
                        project_key: active_proj,
                        is_worldline: state.worldlines.is_candidate_terminal(terminal_id),
                        session_file: session_file.clone(),
                        session_id: sid,
                        title: title.clone(),
                        vt_fallback,
                        redactor,
                    }
                }
                TerminalTabKind::ExternalCli { .. } => InspectorDetailJob::ExternalSession {
                    generation,
                    item_key: item.key.clone(),
                    cli_kind: cli_id.as_deref().and_then(ExternalCli::from_id),
                    cli_label: cli_label.clone(),
                    session_label: session_id.clone().unwrap_or_else(|| title.clone()),
                    transcript_path: tab.transcript_path.clone(),
                    vt_snapshot: tab.emulator.recent_text(250, 24 * 1024),
                    data_dir: state.workspace.data_dir().to_path_buf(),
                    redactor,
                },
                TerminalTabKind::Shell { .. } => return,
            }
        }
    };

    if let Some(wake) = state.bg_wake.clone() {
        state.subagent_inspector.detail_loading = true;
        if !state.subagent_inspector.detail_worker.submit(job, wake) {
            state.subagent_inspector.detail_loading = false;
        }
    } else {
        let res = run_inspector_detail_job(job);
        apply_detail_result(state, res);
    }
}

fn apply_detail_result(state: &mut AppState, res: InspectorDetailResult) {
    if res.generation != state.subagent_inspector.detail_gen {
        return;
    }
    state.subagent_inspector.detail_loading = false;
    if state.subagent_inspector.detail_item_key.as_deref() != Some(res.item_key.as_str()) {
        return;
    }
    match res.result {
        Ok(payload) => {
            match &payload {
                InspectorDetailPayload::Subagent(d) => {
                    if let Some(cached) =
                        state.subagent_inspector.cached_runs.iter_mut().find(|r| {
                            r.parent_terminal_id == d.summary.parent_terminal_id
                                && r.run_id == d.summary.run_id
                        })
                    {
                        *cached = d.summary.clone();
                    }
                    rebuild_inspector_items(state);
                }
                InspectorDetailPayload::BgJob(d) => {
                    if let Some(cached) =
                        state
                            .subagent_inspector
                            .cached_bg_jobs
                            .iter_mut()
                            .find(|j| {
                                j.manifest.terminal_id == d.summary.manifest.terminal_id
                                    && j.manifest.job_id == d.summary.manifest.job_id
                            })
                    {
                        *cached = d.summary.clone();
                    }
                    let active_for_tid = state
                        .subagent_inspector
                        .cached_bg_jobs
                        .iter()
                        .filter(|j| {
                            j.manifest.terminal_id == d.summary.manifest.terminal_id
                                && j.manifest.status.is_active()
                        })
                        .count();
                    if active_for_tid > 0 {
                        state
                            .subagent_inspector
                            .active_bg_jobs_by_tid
                            .insert(d.summary.manifest.terminal_id.clone(), active_for_tid);
                    } else {
                        state
                            .subagent_inspector
                            .active_bg_jobs_by_tid
                            .remove(&d.summary.manifest.terminal_id);
                    }
                    rebuild_inspector_items(state);
                }
                InspectorDetailPayload::Verify { .. }
                | InspectorDetailPayload::Transcript { .. } => {}
            }
            let payload_changed = state.subagent_inspector.detail.as_ref() != Some(&payload);
            state.subagent_inspector.detail = Some(payload);
            state.subagent_inspector.detail_error = None;
            let total = state.subagent_inspector.detail_line_count();
            if total > 0 && state.subagent_inspector.detail_follow {
                if payload_changed {
                    let last = total - 1;
                    state.subagent_inspector.detail_line_cursor = last;
                    state.subagent_inspector.pending_detail_scroll_line = Some(last);
                } else {
                    state.subagent_inspector.detail_line_cursor =
                        state.subagent_inspector.detail_line_cursor.min(total - 1);
                }
            } else if total > 0 {
                state.subagent_inspector.detail_line_cursor =
                    state.subagent_inspector.detail_line_cursor.min(total - 1);
            } else {
                state.subagent_inspector.detail_line_cursor = 0;
            }
        }
        Err(err) => {
            state.subagent_inspector.detail_error = Some(err);
        }
    }
}

pub(crate) fn flush_pending_detail_scroll(state: &mut AppState, tx: &mut Tx) {
    if state.subagent_inspector.open
        && state.subagent_inspector.mode == SubagentInspectorMode::Detail
        && let Some(line) = state.subagent_inspector.pending_detail_scroll_line.take()
    {
        tx.scroll_into_view_in(
            "subagent-inspector-detail-scroll",
            format!("subagent-inspector-detail-line-{line}"),
        );
    } else {
        state.subagent_inspector.pending_detail_scroll_line = None;
    }
}

pub(crate) fn open_checks_for_verify_and_close(
    state: &mut AppState,
    terminal_id: &str,
    tx: &mut Tx,
) {
    let (_, _, _, allowed_tids) = scoped_terminal_ids(state);
    if allowed_tids.contains(terminal_id)
        && let Some(idx) = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == terminal_id)
    {
        state.subagent_inspector.close();
        if std::mem::take(&mut state.subagent_inspector_wake_armed) {
            tx.cancel_wake(rune::WakeKey::new(8));
        }
        if state.active_modal == ActiveModal::SubagentInspector {
            state.active_modal = ActiveModal::None;
        }
        if state.terminals.active_tab().map(|t| t.id.as_str()) != Some(terminal_id) {
            state.activate_terminal_tab(idx);
        }
        state.open_checks_panel();
    } else {
        state.push_toast(
            ToastTone::Info,
            "That session tab is no longer open.".to_string(),
        );
        refresh_inspector_list(state);
    }
}

pub(crate) fn jump_to_tab_and_close(state: &mut AppState, terminal_id: &str, tx: &mut Tx) {
    let (_, _, _, allowed_tids) = scoped_terminal_ids(state);
    if allowed_tids.contains(terminal_id)
        && let Some(idx) = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == terminal_id)
    {
        state.subagent_inspector.close();
        if std::mem::take(&mut state.subagent_inspector_wake_armed) {
            tx.cancel_wake(rune::WakeKey::new(8));
        }
        if state.active_modal == ActiveModal::SubagentInspector {
            state.active_modal = ActiveModal::None;
        }
        state.activate_terminal_tab(idx);
        state.reveal_and_focus_agent_pane(tx);
    } else {
        state.push_toast(
            ToastTone::Info,
            "That session tab is no longer open.".to_string(),
        );
        refresh_inspector_list(state);
    }
}

pub(crate) fn next_subagent_inspector_wake_delay(state: &AppState) -> Option<Duration> {
    if state.bg_wake.is_none() {
        return None;
    }
    if state.subagent_inspector.open {
        if state.subagent_inspector.list_loading || state.subagent_inspector.detail_loading {
            return None;
        }
        let interval = Duration::from_millis(INSPECTOR_AUTO_REFRESH_MS);
        return match state.subagent_inspector.last_refresh_at {
            Some(last) => {
                let elapsed = last.elapsed();
                if elapsed >= interval {
                    Some(Duration::from_millis(50))
                } else {
                    Some(interval - elapsed)
                }
            }
            None => Some(Duration::from_millis(50)),
        };
    }

    // When the inspector is closed, only keep a gentle probe armed if the active tab
    // has running background commands so the footer strip self-clears when they exit.
    let active_tid = state.terminals.active_tab()?.id.as_str();
    if state.subagent_inspector.active_bg_job_count_for(active_tid) == 0
        || state.subagent_inspector.bg_jobs_probe_loading
    {
        return None;
    }
    let interval = Duration::from_millis(BG_JOB_STRIP_REFRESH_MS);
    match state.subagent_inspector.last_bg_jobs_probe_at {
        Some(last) => {
            let elapsed = last.elapsed();
            if elapsed >= interval {
                Some(Duration::from_millis(100))
            } else {
                Some(interval - elapsed)
            }
        }
        None => Some(Duration::from_millis(100)),
    }
}

pub(crate) fn poll_subagent_inspector(state: &mut AppState) -> bool {
    let mut changed = false;
    for res in state.subagent_inspector.list_worker.drain() {
        if res.generation == state.subagent_inspector.list_gen {
            let live_tids: BTreeSet<String> =
                state.terminals.tabs.iter().map(|t| t.id.clone()).collect();
            sync_bg_job_counts_from_list(
                &mut state.subagent_inspector,
                &live_tids,
                &res.allowed_tids,
                &res.bg_jobs,
            );
            state.subagent_inspector.cached_runs = res.runs;
            state.subagent_inspector.cached_bg_jobs = res.bg_jobs;
            state.subagent_inspector.list_loading = false;
            state.subagent_inspector.last_refresh_at = Some(Instant::now());
            rebuild_inspector_items(state);
            changed = true;
        }
    }
    for res in state.subagent_inspector.detail_worker.drain() {
        if res.generation == state.subagent_inspector.detail_gen {
            state.subagent_inspector.last_refresh_at = Some(Instant::now());
            apply_detail_result(state, res);
            changed = true;
        }
    }
    for res in state.subagent_inspector.bg_jobs_probe_worker.drain() {
        if res.generation == state.subagent_inspector.bg_jobs_probe_gen {
            let prev = state
                .subagent_inspector
                .active_bg_job_count_for(&res.terminal_id);
            let tab_still_open = state.terminals.tabs.iter().any(|t| t.id == res.terminal_id);
            let next_count = if tab_still_open { res.active_count } else { 0 };
            if next_count > 0 {
                state
                    .subagent_inspector
                    .active_bg_jobs_by_tid
                    .insert(res.terminal_id, next_count);
            } else {
                state
                    .subagent_inspector
                    .active_bg_jobs_by_tid
                    .remove(&res.terminal_id);
            }
            state.subagent_inspector.bg_jobs_probe_loading = false;
            state.subagent_inspector.last_bg_jobs_probe_at = Some(Instant::now());
            if prev != next_count {
                changed = true;
            }
        }
    }

    // Periodic live refresh while inspector is open and a waker is active.
    if state.subagent_inspector.open
        && state.bg_wake.is_some()
        && !state.subagent_inspector.list_loading
        && !state.subagent_inspector.detail_loading
        && state
            .subagent_inspector
            .last_refresh_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(INSPECTOR_AUTO_REFRESH_MS))
    {
        match state.subagent_inspector.mode {
            SubagentInspectorMode::List => refresh_inspector_list(state),
            SubagentInspectorMode::Detail => {
                refresh_inspector_list(state);
                if let Some(item) = state.subagent_inspector.detail_item().cloned() {
                    load_detail_for_item(state, &item);
                }
            }
        }
    } else if !state.subagent_inspector.open
        && state.bg_wake.is_some()
        && !state.subagent_inspector.bg_jobs_probe_loading
        && state
            .terminals
            .active_tab()
            .is_some_and(|t| state.subagent_inspector.active_bg_job_count_for(&t.id) > 0)
        && state
            .subagent_inspector
            .last_bg_jobs_probe_at
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(BG_JOB_STRIP_REFRESH_MS))
    {
        refresh_active_bg_job_counts(state);
    }
    changed
}

pub(crate) fn handle_inspector_key(state: &mut AppState, event: &KeyEvent, tx: &mut Tx) -> bool {
    if !state.subagent_inspector.open && state.active_modal != ActiveModal::SubagentInspector {
        return false;
    }
    if let Some(chord) = crate::shortcuts::electron_to_rune_chord(
        crate::shortcuts::effective_shortcut(&state.prefs, "inspect-subagents"),
    ) && crate::menu::matches_chord(&chord, event, tx)
    {
        close_inspector_and_restore_focus(state, tx);
        return true;
    }
    // Allow macOS application Quit (`Cmd+Q`) to pass to the OS menu bar while sealing
    // every other shortcut (`Cmd+W`, `Cmd+Shift+W`, `Cmd+.`, `Cmd+Shift+]`, etc.).
    if cfg!(target_os = "macos")
        && event.mods.cmd
        && !event.mods.shift
        && !event.mods.alt
        && !event.mods.ctrl
        && matches!(&event.key, Key::Text(s) if s.eq_ignore_ascii_case("q"))
    {
        return false;
    }
    // Support standard copy chord (`Cmd+C` on macOS, `Ctrl+C` elsewhere) in Detail view.
    let copy_chord = if cfg!(target_os = "macos") {
        event.mods.cmd && !event.mods.ctrl && !event.mods.alt && !event.mods.shift
    } else {
        event.mods.ctrl && !event.mods.cmd && !event.mods.alt && !event.mods.shift
    };
    if copy_chord && matches!(&event.key, Key::Text(s) if s.eq_ignore_ascii_case("c")) {
        if state.subagent_inspector.mode == SubagentInspectorMode::Detail
            && let Some(ref payload) = state.subagent_inspector.detail
        {
            tx.copy(build_copy_text(payload));
        }
        return true;
    }
    let no_primary_mods =
        !event.mods.ctrl && !event.mods.alt && !event.mods.cmd && !event.mods.logo;
    if !no_primary_mods {
        // Seal modal: never allow modifier chords to fall through to underlying panes/menus.
        return true;
    }

    let scroll_selected = |state: &AppState, tx: &mut Tx| {
        if let Some(item) = state.subagent_inspector.selected_item() {
            tx.scroll_into_view_in(
                "subagent-inspector-list",
                format!("subagent-inspector-item-{}", item.key),
            );
        }
    };

    match state.subagent_inspector.mode {
        SubagentInspectorMode::List => match &event.key {
            Key::Escape => {
                close_inspector_and_restore_focus(state, tx);
            }
            Key::Down => {
                state.subagent_inspector.move_selection(1);
                scroll_selected(state, tx);
            }
            Key::Up => {
                state.subagent_inspector.move_selection(-1);
                scroll_selected(state, tx);
            }
            Key::Text(s) if s == "j" => {
                state.subagent_inspector.move_selection(1);
                scroll_selected(state, tx);
            }
            Key::Text(s) if s == "k" => {
                state.subagent_inspector.move_selection(-1);
                scroll_selected(state, tx);
            }
            Key::Tab => {
                let step = if event.mods.shift { -1 } else { 1 };
                state.subagent_inspector.move_selection(step);
                scroll_selected(state, tx);
            }
            Key::Home => {
                state.subagent_inspector.select_first();
                scroll_selected(state, tx);
            }
            Key::End => {
                state.subagent_inspector.select_last();
                scroll_selected(state, tx);
            }
            Key::Enter => {
                enter_selected_inspector_detail(state, tx);
            }
            Key::Text(s) if s == " " => {
                enter_selected_inspector_detail(state, tx);
            }
            Key::Text(s) if s.eq_ignore_ascii_case("x") => {
                if let Some(item) = state.subagent_inspector.selected_item().cloned()
                    && item.can_stop(&state.subagent_inspector.stop_requested_bg_keys)
                {
                    stop_active_item_from_inspector(state, &item);
                }
            }
            Key::Text(s) if s.eq_ignore_ascii_case("r") => {
                refresh_inspector_list(state);
            }
            _ => {}
        },
        SubagentInspectorMode::Detail => match &event.key {
            Key::Escape => {
                return_to_inspector_list(state, tx);
            }
            Key::Left | Key::Text(_)
                if matches!(&event.key, Key::Left)
                    || matches!(&event.key, Key::Text(s) if s == "[") =>
            {
                if !state.subagent_inspector.items.is_empty() {
                    if let Some(pos) = state.subagent_inspector.detail_item_index() {
                        if state.subagent_inspector.items.len() > 1 {
                            state.subagent_inspector.selected = pos;
                            state.subagent_inspector.move_selection(-1);
                            enter_selected_inspector_detail(state, tx);
                        }
                    } else {
                        state.subagent_inspector.selected = state
                            .subagent_inspector
                            .selected
                            .min(state.subagent_inspector.items.len() - 1);
                        enter_selected_inspector_detail(state, tx);
                    }
                }
            }
            Key::Right | Key::Text(_)
                if matches!(&event.key, Key::Right)
                    || matches!(&event.key, Key::Text(s) if s == "]") =>
            {
                if !state.subagent_inspector.items.is_empty() {
                    if let Some(pos) = state.subagent_inspector.detail_item_index() {
                        if state.subagent_inspector.items.len() > 1 {
                            state.subagent_inspector.selected = pos;
                            state.subagent_inspector.move_selection(1);
                            enter_selected_inspector_detail(state, tx);
                        }
                    } else {
                        state.subagent_inspector.selected = state
                            .subagent_inspector
                            .selected
                            .min(state.subagent_inspector.items.len() - 1);
                        enter_selected_inspector_detail(state, tx);
                    }
                }
            }
            Key::Down => {
                let step = detail_scroll_step(state, false);
                step_detail_scroll(state, step, tx);
            }
            Key::Up => {
                state.subagent_inspector.detail_follow = false;
                let step = detail_scroll_step(state, false);
                step_detail_scroll(state, -step, tx);
            }
            Key::Text(s) if s == "j" => {
                let step = detail_scroll_step(state, false);
                step_detail_scroll(state, step, tx);
            }
            Key::Text(s) if s == "k" => {
                state.subagent_inspector.detail_follow = false;
                let step = detail_scroll_step(state, false);
                step_detail_scroll(state, -step, tx);
            }
            Key::PageDown => {
                let step = detail_scroll_step(state, true);
                step_detail_scroll(state, step, tx);
            }
            Key::PageUp => {
                state.subagent_inspector.detail_follow = false;
                let step = detail_scroll_step(state, true);
                step_detail_scroll(state, -step, tx);
            }
            Key::Home => {
                state.subagent_inspector.detail_follow = false;
                let total = state.subagent_inspector.detail_line_count();
                if total > 0 {
                    state.subagent_inspector.detail_line_cursor = 0;
                    tx.scroll_into_view_in(
                        "subagent-inspector-detail-scroll",
                        "subagent-inspector-detail-line-0",
                    );
                }
            }
            Key::End => {
                state.subagent_inspector.detail_follow = state
                    .subagent_inspector
                    .detail_item()
                    .is_some_and(InspectorItem::is_active);
                let total = state.subagent_inspector.detail_line_count();
                if total > 0 {
                    let last = total - 1;
                    state.subagent_inspector.detail_line_cursor = last;
                    tx.scroll_into_view_in(
                        "subagent-inspector-detail-scroll",
                        format!("subagent-inspector-detail-line-{last}"),
                    );
                }
            }
            Key::Text(s) if s.eq_ignore_ascii_case("f") => {
                if state
                    .subagent_inspector
                    .detail_item()
                    .is_some_and(InspectorItem::is_active)
                {
                    let next_follow = !state.subagent_inspector.detail_follow;
                    state.subagent_inspector.detail_follow = next_follow;
                    if next_follow {
                        let total = state.subagent_inspector.detail_line_count();
                        if total > 0 {
                            let last = total - 1;
                            state.subagent_inspector.detail_line_cursor = last;
                            tx.scroll_into_view_in(
                                "subagent-inspector-detail-scroll",
                                format!("subagent-inspector-detail-line-{last}"),
                            );
                        }
                    }
                } else {
                    state.subagent_inspector.detail_follow = false;
                }
            }
            Key::Enter => {
                if let Some(tid) = state
                    .subagent_inspector
                    .detail_item()
                    .and_then(|it| it.live_tab_id())
                    .map(ToString::to_string)
                {
                    jump_to_tab_and_close(state, &tid, tx);
                } else if let Some(tid) = state
                    .subagent_inspector
                    .detail_item()
                    .and_then(|it| it.verify_tab_id())
                    .map(ToString::to_string)
                {
                    open_checks_for_verify_and_close(state, &tid, tx);
                }
            }
            Key::Text(s) if s.eq_ignore_ascii_case("x") => {
                if let Some(item) = state.subagent_inspector.detail_item().cloned()
                    && item.can_stop(&state.subagent_inspector.stop_requested_bg_keys)
                {
                    stop_active_item_from_inspector(state, &item);
                }
            }
            Key::Text(s) if s.eq_ignore_ascii_case("r") => {
                refresh_inspector_list(state);
                if let Some(item) = state.subagent_inspector.detail_item().cloned() {
                    load_detail_for_item(state, &item);
                }
            }
            _ => {}
        },
    }
    true
}

fn detail_scroll_step(state: &AppState, page: bool) -> isize {
    let is_card_view = matches!(
        state.subagent_inspector.detail,
        Some(InspectorDetailPayload::Subagent(_))
    );
    match (is_card_view, page) {
        (true, false) => 1,
        (true, true) => 6,
        (false, false) => 3,
        (false, true) => 12,
    }
}

fn step_detail_scroll(state: &mut AppState, delta: isize, tx: &mut Tx) {
    let total = state.subagent_inspector.detail_line_count();
    if total == 0 {
        return;
    }
    let next = (state.subagent_inspector.detail_line_cursor as isize + delta)
        .clamp(0, (total - 1) as isize) as usize;
    state.subagent_inspector.detail_line_cursor = next;
    if next + 1 < total && delta < 0 {
        state.subagent_inspector.detail_follow = false;
    }
    tx.scroll_into_view_in(
        "subagent-inspector-detail-scroll",
        format!("subagent-inspector-detail-line-{next}"),
    );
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

fn format_token_count(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.1}M", (tokens as f64) / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", (tokens as f64) / 1_000.0)
    } else {
        tokens.to_string()
    }
}

fn format_usage_summary(usage: &UsageTotals) -> Option<String> {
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
            format_token_count(total_in),
            format_token_count(usage.output_tokens)
        ));
    }
    if usage.turns > 0 {
        parts.push(if usage.turns == 1 {
            "1 turn".to_string()
        } else {
            format!("{} turns", usage.turns)
        });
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

fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", (ms as f64) / 1_000.0)
    } else {
        let secs = ms / 1_000;
        format!("{}m {}s", secs / 60, secs % 60)
    }
}

fn status_colors(status: SubagentInspectStatus, p: SeltPalette) -> (&'static str, Color, Color) {
    match status {
        SubagentInspectStatus::Running => ("Running", p.accent, p.accent.alpha(0.14)),
        SubagentInspectStatus::Settling => ("Finishing", p.accent, p.accent.alpha(0.14)),
        SubagentInspectStatus::Settled => ("Done", p.green, p.green.alpha(0.12)),
        SubagentInspectStatus::Failed => ("Failed", p.red, p.red.alpha(0.14)),
        SubagentInspectStatus::Killed => ("Stopped", p.text_dim, p.bg_raised),
    }
}

fn bg_job_status_colors(
    summary: &BgJobSummary,
    stopping: bool,
    p: SeltPalette,
) -> (String, Color, Color) {
    if stopping && summary.manifest.status.is_active() {
        return ("Stopping…".to_string(), p.yellow, p.yellow.alpha(0.14));
    }
    match summary.manifest.status {
        BgJobStatus::Running => ("Running".to_string(), p.accent, p.accent.alpha(0.14)),
        BgJobStatus::Stopped => ("Stopped".to_string(), p.text_dim, p.bg_raised),
        BgJobStatus::Exited => match summary.manifest.exit_code {
            Some(code) if code != 0 => (format!("Exit {code}"), p.red, p.red.alpha(0.14)),
            _ => ("Exited".to_string(), p.green, p.green.alpha(0.12)),
        },
    }
}

fn verify_status_colors(state: VerifyState, p: SeltPalette) -> (&'static str, Color, Color) {
    match state {
        VerifyState::Running => ("Running", p.accent, p.accent.alpha(0.14)),
        VerifyState::Pass => ("Passed", p.green, p.green.alpha(0.12)),
        VerifyState::Fail => ("Failed", p.red, p.red.alpha(0.14)),
        VerifyState::Timeout => ("Timed out", p.red, p.red.alpha(0.14)),
        VerifyState::Cancelled => ("Cancelled", p.text_dim, p.bg_raised),
        VerifyState::Stale => ("Outdated", p.yellow, p.yellow.alpha(0.14)),
        VerifyState::Untested => ("Not run", p.text_dim, p.bg_raised),
    }
}

fn soft_tag(label: String, fg: Color, bg: Color) -> El {
    el().h(18.0)
        .px(6.0)
        .shrink_by(0.0)
        .center()
        .radius(4.0)
        .fill(bg)
        .child(
            text(label)
                .font(TextStyle::new(10.5, 600.0).mono())
                .color(fg)
                .a11y_hidden(),
        )
}

fn status_pill(label: String, fg: Color, bg: Color) -> El {
    el().h(18.0)
        .px(7.0)
        .shrink_by(0.0)
        .center()
        .radius(999.0)
        .fill(bg)
        .child(
            text(label)
                .font(TextStyle::new(10.5, 500.0))
                .color(fg)
                .a11y_hidden(),
        )
}

fn list_row(
    item: &InspectorItem,
    is_selected: bool,
    stopping: bool,
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let mut extra_tags: Vec<(String, Color, Color)> = Vec::new();
    let mut plain_status: Option<(String, Color)> = None;
    let mut status_badge: Option<(String, Color, Color)> = None;
    let mut mono_metric: Option<String> = None;

    let (title, subtitle, kind_badge, kind_fg, kind_bg, is_live, age) = match &item.kind {
        InspectorItemKind::BackgroundSubagent {
            summary,
            parent_title,
            has_pending_approval,
        } => {
            if *has_pending_approval {
                status_badge = Some(("Approval".to_string(), p.yellow, p.yellow.alpha(0.14)));
            } else {
                let (st_lbl, st_fg, st_bg) = status_colors(summary.status, p);
                status_badge = Some((st_lbl.to_string(), st_fg, st_bg));
            }
            let sub = summary
                .latest_activity
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(summary.task.as_str());
            let kind_lbl = if summary.read_only {
                "Subagent · RO"
            } else {
                "Subagent"
            };
            let age =
                (summary.created_at > 0).then(|| format_elapsed_ago(summary.created_at, now_ms));
            (
                format!("{} · {}", summary.run_id, summary.task),
                format!("{parent_title} · {} · {sub}", summary.model),
                kind_lbl.to_string(),
                p.accent,
                p.accent.alpha(0.12),
                summary.status.is_active(),
                age,
            )
        }
        InspectorItemKind::ExternalSubagent {
            parent_title,
            cli_label,
            subagent_id,
            agent_type,
            description,
            ..
        } => {
            status_badge = Some(("Running".to_string(), p.accent, p.accent.alpha(0.14)));
            let title = match agent_type.as_deref() {
                Some(kind) if kind != subagent_id => format!("{kind} ({subagent_id})"),
                _ => subagent_id.clone(),
            };
            let subtitle = match description.as_deref() {
                Some(desc) => format!("{desc} · inside {parent_title}"),
                None => format!("Inside {parent_title}"),
            };
            (
                title,
                subtitle,
                cli_label.clone(),
                p.purple,
                p.purple.alpha(0.14),
                true,
                None,
            )
        }
        InspectorItemKind::BgJob {
            summary,
            parent_title,
        } => {
            status_badge = Some(bg_job_status_colors(summary, stopping, p));
            if summary.log_bytes > 0 {
                mono_metric = Some(format_byte_size(summary.log_bytes));
            }
            if let Some(ref rid) = summary.manifest.run_id {
                extra_tags.push((rid.clone(), p.accent, p.accent.alpha(0.12)));
            }
            let detail_line = summary
                .latest_output
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(summary.manifest.cwd.as_str());
            let age = (summary.manifest.started_at > 0)
                .then(|| format_elapsed_ago(summary.manifest.started_at, now_ms));
            (
                format!("{} · {}", summary.manifest.job_id, summary.manifest.command),
                format!("{parent_title} · {detail_line}"),
                "Background".to_string(),
                p.text_dim,
                p.bg_raised,
                summary.manifest.status.is_active(),
                age,
            )
        }
        InspectorItemKind::VerifyRun {
            parent_title, info, ..
        } => {
            let (st_lbl, st_fg, st_bg) = verify_status_colors(info.state, p);
            status_badge = Some((st_lbl.to_string(), st_fg, st_bg));
            let cmd_label = info
                .command
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or("Project tests");
            let sub = info
                .stale_reason
                .as_deref()
                .or(info.summary.as_deref())
                .filter(|s| !s.is_empty())
                .map(|s| format!("{parent_title} · {s}"))
                .unwrap_or_else(|| parent_title.clone());
            let age = info
                .result
                .as_ref()
                .map(|r| r.finished_at_ms.max(r.started_at_ms))
                .filter(|&ts| ts > 0)
                .map(|ts| format_elapsed_ago(ts, now_ms));
            (
                format!("Verify · {cmd_label}"),
                sub,
                "Checks".to_string(),
                p.text_dim,
                p.bg_raised,
                info.state == VerifyState::Running,
                age,
            )
        }
        InspectorItemKind::ChildSession {
            title,
            cli_label,
            model,
            busy,
            exited,
            standby,
            waiting_on_tasks,
            blocked_reason,
            review_tasks,
            scheduled_title,
            active_bg_jobs,
            is_direct_child,
            is_parent,
            ..
        } => {
            // Craft Rule #6 ("Badges are for exceptions"): reserve pills for attention/active states
            // and render normal expected states ("Idle", "Exited") as quiet plain text.
            if *exited {
                plain_status = Some(("Exited".to_string(), p.text_dim.alpha(0.75)));
            } else if blocked_reason.is_some() {
                status_badge = Some(("Blocked".to_string(), p.red, p.red.alpha(0.14)));
            } else if *standby {
                status_badge = Some(("StandBy".to_string(), p.yellow, p.yellow.alpha(0.14)));
            } else if *busy {
                status_badge = Some(("Working".to_string(), p.accent, p.accent.alpha(0.14)));
            } else {
                plain_status = Some(("Idle".to_string(), p.text_dim.alpha(0.8)));
            }
            if !review_tasks.is_empty() {
                let label = if review_tasks.len() == 1 {
                    review_tasks[0].clone()
                } else {
                    format!("{} +{}", review_tasks[0], review_tasks.len() - 1)
                };
                extra_tags.push((label, p.purple, p.purple.alpha(0.14)));
            }
            if scheduled_title.is_some() {
                extra_tags.push(("Scheduled".to_string(), p.text_dim, p.bg_raised));
            }
            if *active_bg_jobs > 0 {
                extra_tags.push((
                    format!("+{active_bg_jobs} bg"),
                    p.accent,
                    p.accent.alpha(0.12),
                ));
            }

            let rel = if !review_tasks.is_empty() {
                "Reviewer"
            } else if scheduled_title.is_some() {
                "Scheduled run"
            } else if *is_direct_child {
                "Delegated child"
            } else if *is_parent {
                "Parent session"
            } else {
                "Project session"
            };
            let mut sub_parts = vec![rel.to_string()];
            if let Some(m) = model.as_deref().filter(|s| !s.is_empty()) {
                sub_parts.push(m.to_string());
            }
            if let Some(reason) = blocked_reason.as_deref().filter(|s| !s.is_empty()) {
                sub_parts.push(reason.to_string());
            } else if *standby && !waiting_on_tasks.is_empty() {
                sub_parts.push(format!("Waiting on {}", waiting_on_tasks.join(", ")));
            } else if let Some(sched) = scheduled_title.as_deref().filter(|s| !s.is_empty()) {
                sub_parts.push(sched.to_string());
            }
            (
                title.clone(),
                sub_parts.join(" · "),
                cli_label.clone(),
                p.purple,
                p.purple.alpha(0.14),
                *busy && !*exited,
                None,
            )
        }
    };

    let mut meta_right = row().shrink_by(0.0).center_y().gap(6.0);
    if let Some(metric) = mono_metric {
        meta_right = meta_right.child(
            text(metric)
                .font(TextStyle::new(11.0, 400.0).mono())
                .color(p.text_dim.alpha(0.75))
                .shrink_by(0.0)
                .a11y_hidden(),
        );
    }
    if let Some(age_str) = age {
        meta_right = meta_right.child(
            text(age_str)
                .font(TextStyle::new(11.0, 400.0).mono())
                .color(p.text_dim.alpha(0.7))
                .shrink_by(0.0)
                .a11y_hidden(),
        );
    }
    for (lbl, fg, bg) in extra_tags {
        meta_right = meta_right.child(soft_tag(lbl, fg, bg));
    }
    meta_right = meta_right.child(soft_tag(kind_badge, kind_fg, kind_bg));
    if let Some((st_lbl, st_fg, st_bg)) = status_badge {
        meta_right = meta_right.child(status_pill(st_lbl, st_fg, st_bg));
    } else if let Some((st_lbl, st_fg)) = plain_status {
        meta_right = meta_right.child(
            text(st_lbl)
                .font(TextStyle::new(11.0, 400.0))
                .color(st_fg)
                .shrink_by(0.0)
                .a11y_hidden(),
        );
    }

    let mut lead = row().grow(1.0).min_w(0.0).center_y().gap(10.0);
    if is_live {
        lead = lead.child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .shrink_by(0.0)
                .fill(p.accent)
                .a11y_hidden(),
        );
    }
    lead = lead.child(
        col()
            .grow(1.0)
            .min_w(0.0)
            .gap(2.0)
            .child(
                text(title.clone())
                    .font(TextStyle::new(
                        12.5,
                        if is_selected { 600.0 } else { 500.0 },
                    ))
                    .color(p.text)
                    .min_w(0.0)
                    .truncate()
                    .a11y_hidden(),
            )
            .child(
                text(subtitle)
                    .font(TextStyle::new(11.5, 400.0))
                    .color(p.text_dim)
                    .min_w(0.0)
                    .truncate()
                    .a11y_hidden(),
            ),
    );

    let click_key = item.key.clone();
    let mut r = row()
        .key(format!("subagent-inspector-item-{}", item.key))
        .role("menuitem")
        .label(title)
        .checked(is_selected)
        .focusable(true)
        .w_full()
        .min_w(0.0)
        .px(14.0)
        .py(10.0)
        .center_y()
        .justify_between()
        .gap(10.0)
        .cursor(Cursor::Pointer)
        .hover(if is_selected {
            p.accent.alpha(0.14)
        } else {
            p.bg_hover.alpha(0.65)
        })
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            if let Some(pos) = s
                .subagent_inspector
                .items
                .iter()
                .position(|it| it.key == click_key)
            {
                s.subagent_inspector.selected = pos;
                s.subagent_inspector.user_navigated = true;
                enter_selected_inspector_detail(s, tx);
            }
        })
        .child(lead)
        .child(meta_right);

    if is_selected {
        r = r.fill(p.accent.alpha(0.10));
    }
    r
}

fn inspector_section(
    section_key: &'static str,
    heading: &'static str,
    rows: &[(usize, &InspectorItem)],
    state: &AppState,
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let selected = state.subagent_inspector.selected;
    let mut group = hairline_container(p);
    for (pos, (idx, item)) in rows.iter().enumerate() {
        if pos > 0 {
            group = group.child(
                el().key(format!("subagent-inspector-div-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        let stopping = state
            .subagent_inspector
            .stop_requested_bg_keys
            .contains(&item.key);
        group = group.child(list_row(item, *idx == selected, stopping, now_ms, p));
    }
    col()
        .key(section_key)
        .w_full()
        .min_w(0.0)
        .gap(6.0)
        .child(el().w_full().px(2.0).child(section_label(heading, p)))
        .child(group)
}

fn build_copy_text(detail: &InspectorDetailPayload) -> String {
    match detail {
        InspectorDetailPayload::Subagent(d) => {
            let mut parts = vec![
                format!(
                    "Subagent {} ({})",
                    d.summary.run_id,
                    d.summary.status.as_str()
                ),
                format!("Model: {}/{}", d.summary.provider, d.summary.model),
            ];
            if let Some(usage_str) = d.usage.as_ref().and_then(format_usage_summary) {
                parts.push(format!("Usage: {usage_str}"));
            }
            parts.push(format!("Task:\n{}", d.brief));
            if !d.touched.is_empty() {
                parts.push(format!("Touched: {}", d.touched.join(", ")));
            }
            if !d.events.is_empty() {
                let mut log = String::from("Activity:");
                for ev in &d.events {
                    log.push('\n');
                    log.push_str(&format!("- [{}] {}", ev.kind.label(), ev.label));
                    if !ev.detail.is_empty() {
                        log.push_str(&format!(": {}", ev.detail));
                    }
                }
                parts.push(log);
            }
            if let Some(ref res) = d.result {
                parts.push(format!("Result:\n{res}"));
            }
            if let Some(ref err) = d.error {
                parts.push(format!("Error:\n{err}"));
            }
            parts.join("\n\n")
        }
        InspectorDetailPayload::BgJob(d) => {
            let mut parts = vec![
                format!(
                    "Background {} ({})",
                    d.summary.manifest.job_id,
                    d.summary.manifest.status.as_str()
                ),
                format!("Command: {}", d.summary.manifest.command),
                format!("Directory: {}", d.summary.manifest.cwd),
            ];
            if let Some(code) = d.summary.manifest.exit_code {
                parts.push(format!("Exit code: {code}"));
            }
            if !d.output.is_empty() {
                parts.push(format!("Output:\n{}", d.output));
            }
            parts.join("\n\n")
        }
        InspectorDetailPayload::Verify { raw_text, .. }
        | InspectorDetailPayload::Transcript { raw_text, .. } => raw_text.clone(),
    }
}

fn detail_body_view(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let mut body = col()
        .key("subagent-inspector-detail-scroll")
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(16.0)
        .gap(12.0)
        .scroll(ScrollSpec::default());

    if let Some(ref err) = state.subagent_inspector.detail_error {
        body = body.child(
            col()
                .key("subagent-inspector-detail-error")
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(12.0)
                .gap(8.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.red.alpha(0.35))
                .child(
                    text(err.clone())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.red)
                        .w_full()
                        .wrap_anywhere(),
                )
                .child(copy_text_button::<AppState>(
                    "subagent-inspector-copy-error",
                    "Copy error",
                    "Copy inspector error message",
                    err.clone(),
                    p,
                )),
        );
        return body;
    }

    let Some(ref payload) = state.subagent_inspector.detail else {
        let (msg, sub) = if state.subagent_inspector.detail_loading {
            ("Loading live output…", "")
        } else {
            ("No output captured yet.", "Press r to refresh.")
        };
        return body.child(empty_card(msg, sub, p));
    };

    match payload {
        InspectorDetailPayload::Subagent(d) => {
            let mut line_idx = 0usize;
            let (st_lbl, st_fg, st_bg) = status_colors(d.summary.status, p);
            let mut meta = row().w_full().min_w(0.0).center_y().gap(8.0).flex_wrap();
            meta = meta
                .child(
                    status_pill(st_lbl.to_string(), st_fg, st_bg)
                        .key("subagent-inspector-detail-status"),
                )
                .child(
                    text(format!("{}/{}", d.summary.provider, d.summary.model))
                        .font(mono)
                        .color(p.text_dim),
                );
            if !d.summary.effort.is_empty() {
                meta = meta.child(
                    text(format!("· effort {}", d.summary.effort))
                        .font(mono)
                        .color(p.text_dim.alpha(0.75)),
                );
            }
            if d.summary.read_only {
                meta = meta.child(soft_tag("Read-only".to_string(), p.text_dim, p.bg_raised));
            }
            if let Some(usage_str) = d.usage.as_ref().and_then(format_usage_summary) {
                meta = meta.child(
                    text(format!("· {usage_str}"))
                        .key("subagent-inspector-usage")
                        .font(mono)
                        .color(p.text_dim),
                );
            }
            body = body.child(meta);

            // Inline pending command approvals for this subagent (no nested modal; quiet alert card).
            for req in state.plan_board_ui.pending_approvals.iter().filter(|r| {
                r.parent_terminal_id == d.summary.parent_terminal_id && r.run_id == d.summary.run_id
            }) {
                let req_id_approve = req.request_id.clone();
                let req_id_deny = req.request_id.clone();
                let cmd_text = state.secret_vault.redact_str(&req.command);
                let reason_text = state.secret_vault.redact_str(&req.reason);
                let mut card = col()
                    .key(format!("subagent-inspector-approval-{}", req.request_id))
                    .w_full()
                    .min_w(0.0)
                    .px(14.0)
                    .py(12.0)
                    .gap(8.0)
                    .radius(radius::MD)
                    .continuous_corners()
                    .clip_rounded(radius::MD)
                    .fill(p.yellow.alpha(0.08))
                    .border(1.0, p.yellow.alpha(0.35))
                    .child(
                        text("APPROVAL REQUIRED")
                            .font(TextStyle::new(10.5, 600.0))
                            .color(p.yellow),
                    )
                    .child(
                        text(cmd_text)
                            .font(mono)
                            .color(p.text)
                            .w_full()
                            .wrap_anywhere(),
                    );
                if !reason_text.trim().is_empty() {
                    card = card.child(
                        text(reason_text)
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text_dim)
                            .w_full()
                            .wrap_anywhere(),
                    );
                }
                card = card.child(
                    row()
                        .w_full()
                        .center_y()
                        .gap(8.0)
                        .child(action_pill_sized(
                            format!("subagent-inspector-approve-{}", req.request_id),
                            "Approve command",
                            26.0,
                            ButtonStyle::Tinted(p.green),
                            p,
                            move |s| {
                                s.decide_subagent_approval_by_id(&req_id_approve, true);
                                refresh_inspector_list(s);
                                if let Some(item) = s.subagent_inspector.detail_item().cloned() {
                                    load_detail_for_item(s, &item);
                                }
                            },
                        ))
                        .child(action_pill_sized(
                            format!("subagent-inspector-deny-{}", req.request_id),
                            "Deny",
                            26.0,
                            ButtonStyle::Tinted(p.red),
                            p,
                            move |s| {
                                s.decide_subagent_approval_by_id(&req_id_deny, false);
                                refresh_inspector_list(s);
                                if let Some(item) = s.subagent_inspector.detail_item().cloned() {
                                    load_detail_for_item(s, &item);
                                }
                            },
                        )),
                );
                body = body.child(card);
            }

            if !d.summary.paths.is_empty() || !d.touched.is_empty() {
                let mut paths_col = col().w_full().min_w(0.0).gap(4.0);
                if !d.summary.paths.is_empty() {
                    paths_col = paths_col.child(
                        text(format!("Claimed: {}", d.summary.paths.join(", ")))
                            .font(mono)
                            .color(p.text_dim)
                            .w_full()
                            .wrap_anywhere(),
                    );
                }
                if !d.touched.is_empty() {
                    paths_col = paths_col.child(
                        text(format!("Touched: {}", d.touched.join(", ")))
                            .font(mono)
                            .color(p.green)
                            .w_full()
                            .wrap_anywhere(),
                    );
                }
                body = body.child(paths_col);
            }

            // Task card
            body = body.child(
                col()
                    .key(format!("subagent-inspector-detail-line-{line_idx}"))
                    .w_full()
                    .min_w(0.0)
                    .px(14.0)
                    .py(12.0)
                    .gap(6.0)
                    .radius(radius::MD)
                    .continuous_corners()
                    .clip_rounded(radius::MD)
                    .fill(p.bg_panel)
                    .border(1.0, p.border.alpha(0.55))
                    .child(section_label("TASK", p))
                    .child(
                        text(d.brief.clone())
                            .font(TextStyle::new(12.0, 400.0))
                            .color(p.text.alpha(0.92))
                            .w_full()
                            .wrap_anywhere(),
                    ),
            );
            line_idx += 1;

            // Activity trace
            if !d.events.is_empty() {
                body = body.child(section_label(format!("ACTIVITY · {}", d.events.len()), p));
                let mut list = hairline_container(p);
                for (pos, ev) in d.events.iter().enumerate() {
                    if pos > 0 {
                        list = list.child(
                            el().key(format!("subagent-inspector-ev-div-{pos}"))
                                .w_full()
                                .h(1.0)
                                .fill(p.border.alpha(0.45)),
                        );
                    }
                    let (tag_fg, tag_bg) = match ev.kind {
                        SubagentTraceKind::ToolStart | SubagentTraceKind::Intervention => {
                            (p.yellow, p.yellow.alpha(0.14))
                        }
                        SubagentTraceKind::ToolEnd | SubagentTraceKind::Settled => match ev.ok {
                            Some(false) => (p.red, p.red.alpha(0.14)),
                            _ => (p.green, p.green.alpha(0.12)),
                        },
                        SubagentTraceKind::Assistant | SubagentTraceKind::Outbox => {
                            (p.accent, p.accent.alpha(0.12))
                        }
                        SubagentTraceKind::Inbox => (p.purple, p.purple.alpha(0.14)),
                        SubagentTraceKind::ToolOutput | SubagentTraceKind::Start => {
                            (p.text_dim, p.bg_raised)
                        }
                    };
                    let mut ev_col = col()
                        .key(format!("subagent-inspector-detail-line-{line_idx}"))
                        .w_full()
                        .min_w(0.0)
                        .px(12.0)
                        .py(8.0)
                        .gap(4.0)
                        .child(
                            row()
                                .w_full()
                                .min_w(0.0)
                                .center_y()
                                .gap(8.0)
                                .child(
                                    el().h(18.0)
                                        .px(6.0)
                                        .shrink_by(0.0)
                                        .center()
                                        .radius(4.0)
                                        .fill(tag_bg)
                                        .child(
                                            text(ev.kind.label())
                                                .font(TextStyle::new(10.0, 600.0).mono())
                                                .color(tag_fg),
                                        ),
                                )
                                .child(
                                    text(ev.label.clone())
                                        .font(TextStyle::new(12.0, 500.0).mono())
                                        .color(p.text)
                                        .min_w(0.0)
                                        .truncate(),
                                ),
                        );
                    if !ev.detail.is_empty() {
                        ev_col = ev_col.child(
                            text(ev.detail.clone())
                                .font(if matches!(ev.kind, SubagentTraceKind::Assistant) {
                                    TextStyle::new(12.0, 400.0)
                                } else {
                                    mono
                                })
                                .color(p.text_dim)
                                .w_full()
                                .wrap_anywhere(),
                        );
                    }
                    list = list.child(ev_col);
                    line_idx += 1;
                }
                body = body.child(list);
            }

            if let Some(ref res) = d.result {
                body = body.child(
                    col()
                        .key(format!("subagent-inspector-detail-line-{line_idx}"))
                        .w_full()
                        .min_w(0.0)
                        .px(14.0)
                        .py(12.0)
                        .gap(6.0)
                        .radius(radius::MD)
                        .continuous_corners()
                        .clip_rounded(radius::MD)
                        .fill(p.bg_panel)
                        .border(1.0, p.border.alpha(0.55))
                        .child(section_label("RESULT", p))
                        .child(
                            text(res.clone())
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text.alpha(0.92))
                                .w_full()
                                .wrap_anywhere(),
                        ),
                );
                line_idx += 1;
            }
            if let Some(ref err) = d.error {
                body = body.child(
                    col()
                        .key(format!("subagent-inspector-detail-line-{line_idx}"))
                        .w_full()
                        .min_w(0.0)
                        .px(14.0)
                        .py(12.0)
                        .gap(8.0)
                        .radius(radius::MD)
                        .continuous_corners()
                        .clip_rounded(radius::MD)
                        .fill(p.bg_panel)
                        .border(1.0, p.red.alpha(0.35))
                        .child(section_label("ERROR", p))
                        .child(
                            text(err.clone())
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.red)
                                .w_full()
                                .wrap_anywhere(),
                        )
                        .child(copy_text_button::<AppState>(
                            "subagent-inspector-copy-subagent-error",
                            "Copy error",
                            "Copy subagent error message",
                            err.clone(),
                            p,
                        )),
                );
            }
        }
        InspectorDetailPayload::BgJob(d) => {
            let stopping = state
                .subagent_inspector
                .detail_item_key
                .as_deref()
                .is_some_and(|k| state.subagent_inspector.stop_requested_bg_keys.contains(k));
            let (st_lbl, st_fg, st_bg) = bg_job_status_colors(&d.summary, stopping, p);
            let mut meta = row().w_full().min_w(0.0).center_y().gap(8.0).flex_wrap();
            meta = meta
                .child(status_pill(st_lbl, st_fg, st_bg).key("subagent-inspector-detail-status"))
                .child(
                    text(d.summary.manifest.cwd.clone())
                        .font(mono)
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                );
            if d.summary.log_bytes > 0 {
                meta = meta.child(
                    text(format!("· {}", format_byte_size(d.summary.log_bytes)))
                        .font(mono)
                        .color(p.text_dim.alpha(0.75)),
                );
            }
            if let Some(ref rid) = d.summary.manifest.run_id {
                meta = meta.child(soft_tag(
                    format!("Subagent {rid}"),
                    p.accent,
                    p.accent.alpha(0.12),
                ));
            }
            if d.truncated {
                meta = meta.child(
                    text("· showing latest 64 KiB")
                        .font(mono)
                        .color(p.text_dim.alpha(0.7)),
                );
            }
            body = body.child(meta);

            // Command card (line 0)
            body = body.child(
                col()
                    .key("subagent-inspector-detail-line-0")
                    .w_full()
                    .min_w(0.0)
                    .px(14.0)
                    .py(12.0)
                    .gap(6.0)
                    .radius(radius::MD)
                    .continuous_corners()
                    .clip_rounded(radius::MD)
                    .fill(p.bg_panel)
                    .border(1.0, p.border.alpha(0.55))
                    .child(section_label("COMMAND", p))
                    .child(
                        text(d.summary.manifest.command.clone())
                            .font(mono)
                            .color(p.text)
                            .w_full()
                            .wrap_anywhere(),
                    ),
            );

            // Live output box (lines 1..)
            body = body.child(section_label("OUTPUT", p));
            let mut out_box = col()
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(12.0)
                .gap(3.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55));
            let lines: Vec<&str> = d.output.lines().collect();
            if lines.is_empty() {
                out_box = out_box.child(
                    text("No output written yet.")
                        .key("subagent-inspector-detail-line-1")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.75)),
                );
            } else {
                for (idx, line) in lines.iter().enumerate() {
                    out_box = out_box.child(
                        text(if line.is_empty() {
                            " ".to_string()
                        } else {
                            (*line).to_string()
                        })
                        .key(format!("subagent-inspector-detail-line-{}", idx + 1))
                        .font(mono)
                        .color(p.text.alpha(0.92))
                        .w_full()
                        .wrap_anywhere(),
                    );
                }
            }
            body = body.child(out_box);
        }
        InspectorDetailPayload::Verify {
            info,
            lines,
            raw_text: _,
        } => {
            let (st_lbl, st_fg, st_bg) = verify_status_colors(info.state, p);
            let mut meta = row().w_full().min_w(0.0).center_y().gap(8.0).flex_wrap();
            meta = meta.child(
                status_pill(st_lbl.to_string(), st_fg, st_bg)
                    .key("subagent-inspector-detail-status"),
            );
            if let Some(ref cmd) = info.command {
                meta = meta.child(
                    text(cmd.clone())
                        .font(mono)
                        .color(p.text_dim)
                        .min_w(0.0)
                        .truncate(),
                );
            }
            if let Some(ref res) = info.result {
                if let Some(code) = res.exit_code {
                    meta = meta.child(
                        text(format!("· exit {code}"))
                            .font(mono)
                            .color(if code == 0 { p.green } else { p.red }),
                    );
                }
                let dur = res.finished_at_ms.saturating_sub(res.started_at_ms);
                if dur > 0 {
                    meta = meta.child(
                        text(format!("· {}", format_duration_ms(dur)))
                            .font(mono)
                            .color(p.text_dim.alpha(0.75)),
                    );
                }
            }
            body = body.child(meta);

            if let Some(ref reason) = info.stale_reason {
                body = body.child(
                    text(reason.clone())
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.yellow)
                        .w_full()
                        .wrap_anywhere(),
                );
            }

            body = body.child(section_label("VERIFICATION OUTPUT", p));
            let mut report_box = col()
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(12.0)
                .gap(3.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55));
            if lines.is_empty() {
                report_box = report_box.child(
                    text("No verification output captured yet.")
                        .key("subagent-inspector-detail-line-0")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.75)),
                );
            } else {
                for (idx, line) in lines.iter().enumerate() {
                    report_box = report_box.child(
                        text(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line.clone()
                        })
                        .key(format!("subagent-inspector-detail-line-{idx}"))
                        .font(mono)
                        .color(p.text.alpha(0.92))
                        .w_full()
                        .wrap_anywhere(),
                    );
                }
            }
            body = body.child(report_box);
        }
        InspectorDetailPayload::Transcript {
            header,
            lines,
            raw_text: _,
        } => {
            body = body.child(section_label(header.clone(), p));
            let mut transcript_box = col()
                .w_full()
                .min_w(0.0)
                .px(14.0)
                .py(12.0)
                .gap(3.0)
                .radius(radius::MD)
                .continuous_corners()
                .clip_rounded(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, p.border.alpha(0.55));
            if lines.is_empty() {
                transcript_box = transcript_box.child(
                    text("No transcript lines captured yet.")
                        .key("subagent-inspector-detail-line-0")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.text_dim.alpha(0.75)),
                );
            } else {
                for (idx, line) in lines.iter().enumerate() {
                    transcript_box = transcript_box.child(
                        text(if line.is_empty() {
                            " ".to_string()
                        } else {
                            line.clone()
                        })
                        .key(format!("subagent-inspector-detail-line-{idx}"))
                        .font(mono)
                        .color(p.text.alpha(0.92))
                        .w_full()
                        .wrap_anywhere(),
                    );
                }
            }
            body = body.child(transcript_box);
        }
    }

    body
}

enum DetailStopAction {
    Subagent {
        parent_tid: String,
        run_id: String,
        created_at: u64,
    },
    BgJob {
        item_key: String,
        terminal_id: String,
        job_id: String,
    },
    Verify {
        terminal_id: String,
    },
}

enum DetailPrimaryAction {
    OpenTab(String),
    OpenChecks(String),
}

pub(crate) fn subagent_inspector_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if !state.subagent_inspector.open {
        return None;
    }

    let now_ms = now_epoch_ms();
    let total_items = state.subagent_inspector.items.len();
    let active_items = state
        .subagent_inspector
        .items
        .iter()
        .filter(|i| i.is_active())
        .count();

    let header = match state.subagent_inspector.mode {
        SubagentInspectorMode::List => {
            let subtitle = if state.subagent_inspector.list_loading && total_items == 0 {
                "Loading…".to_string()
            } else if active_items > 0 {
                format!("{active_items} active · {total_items} total")
            } else {
                format!("{total_items} total")
            };
            row()
                .w_full()
                .h(42.0)
                .px(16.0)
                .center_y()
                .justify_between()
                .gap(10.0)
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    row()
                        .min_w(0.0)
                        .center_y()
                        .gap(8.0)
                        .child(
                            text("Subagents & Sessions")
                                .font(TextStyle::new(13.0, 600.0))
                                .color(p.text)
                                .shrink_by(0.0),
                        )
                        .child(
                            text("·")
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim.alpha(0.55))
                                .shrink_by(0.0),
                        )
                        .child(
                            text(subtitle)
                                .font(TextStyle::new(12.0, 400.0))
                                .color(p.text_dim)
                                .min_w(0.0)
                                .truncate(),
                        ),
                )
                .child(
                    el().key("subagent-inspector-close")
                        .role("button")
                        .label("Close subagent inspector")
                        .focusable(true)
                        .h(26.0)
                        .px(8.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            close_inspector_and_restore_focus(s, tx);
                        })
                        .child(
                            text("Esc")
                                .font(TextStyle::new(10.5, 500.0).mono())
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                )
        }
        SubagentInspectorMode::Detail => {
            let live_item = state.subagent_inspector.detail_item();
            let item_gone = live_item.is_none();
            let pinned = live_item.or(state.subagent_inspector.detail_item_snapshot.as_ref());
            let (title, stop_action, primary_action, is_bg_stopping) = match pinned {
                Some(it) => match &it.kind {
                    InspectorItemKind::BackgroundSubagent { summary, .. } => {
                        let stop = (!item_gone && summary.status.is_active()).then(|| {
                            DetailStopAction::Subagent {
                                parent_tid: summary.parent_terminal_id.clone(),
                                run_id: summary.run_id.clone(),
                                created_at: summary.created_at,
                            }
                        });
                        (format!("Subagent {}", summary.run_id), stop, None, false)
                    }
                    InspectorItemKind::ExternalSubagent {
                        terminal_id,
                        subagent_id,
                        cli_label,
                        ..
                    } => (
                        format!("{cli_label} · {subagent_id}"),
                        None,
                        (!item_gone).then(|| DetailPrimaryAction::OpenTab(terminal_id.clone())),
                        false,
                    ),
                    InspectorItemKind::BgJob { summary, .. } => {
                        let stopping = state
                            .subagent_inspector
                            .stop_requested_bg_keys
                            .contains(&it.key);
                        let stop = (!item_gone && summary.manifest.status.is_active() && !stopping)
                            .then(|| DetailStopAction::BgJob {
                                item_key: it.key.clone(),
                                terminal_id: summary.manifest.terminal_id.clone(),
                                job_id: summary.manifest.job_id.clone(),
                            });
                        (
                            format!("Background {}", summary.manifest.job_id),
                            stop,
                            None,
                            stopping && summary.manifest.status.is_active(),
                        )
                    }
                    InspectorItemKind::VerifyRun {
                        terminal_id,
                        parent_title,
                        info,
                        ..
                    } => {
                        let stop = (!item_gone && info.state == VerifyState::Running).then(|| {
                            DetailStopAction::Verify {
                                terminal_id: terminal_id.clone(),
                            }
                        });
                        (
                            format!("Verify · {parent_title}"),
                            stop,
                            (!item_gone)
                                .then(|| DetailPrimaryAction::OpenChecks(terminal_id.clone())),
                            false,
                        )
                    }
                    InspectorItemKind::ChildSession {
                        terminal_id,
                        title,
                        cli_label,
                        ..
                    } => (
                        format!("{title} · {cli_label}"),
                        None,
                        (!item_gone).then(|| DetailPrimaryAction::OpenTab(terminal_id.clone())),
                        false,
                    ),
                },
                None => ("Inspector".to_string(), None, None, false),
            };

            let mut actions = row().shrink_by(0.0).center_y().gap(6.0);
            if item_gone {
                actions = actions.child(
                    row()
                        .key("subagent-inspector-ended-pill")
                        .h(24.0)
                        .px(8.0)
                        .shrink_by(0.0)
                        .center_y()
                        .radius(999.0)
                        .fill(p.bg_raised)
                        .child(
                            text("Ended / Closed")
                                .font(TextStyle::new(11.0, 500.0))
                                .color(p.text_dim),
                        ),
                );
            } else if state.subagent_inspector.detail_follow
                && pinned.is_some_and(InspectorItem::is_active)
            {
                actions = actions.child(
                    status_pill("Following".to_string(), p.accent, p.accent.alpha(0.14))
                        .key("subagent-inspector-following-pill"),
                );
            }
            if is_bg_stopping {
                actions = actions.child(status_pill(
                    "Stopping…".to_string(),
                    p.yellow,
                    p.yellow.alpha(0.14),
                ));
            }
            if let Some(ref payload) = state.subagent_inspector.detail {
                actions = actions.child(copy_text_button::<AppState>(
                    "subagent-inspector-copy",
                    "Copy",
                    "Copy inspected output",
                    build_copy_text(payload),
                    p,
                ));
            }
            if let Some(stop) = stop_action {
                let label = match &stop {
                    DetailStopAction::Verify { .. } => "Cancel",
                    _ => "Stop",
                };
                actions = actions.child(action_pill_sized(
                    "subagent-inspector-stop",
                    label,
                    28.0,
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| match &stop {
                        DetailStopAction::Subagent {
                            parent_tid,
                            run_id,
                            created_at,
                        } => stop_subagent_from_inspector(s, parent_tid, run_id, *created_at),
                        DetailStopAction::BgJob {
                            item_key,
                            terminal_id,
                            job_id,
                        } => stop_bg_job_from_inspector(s, item_key, terminal_id, job_id),
                        DetailStopAction::Verify { terminal_id } => {
                            cancel_verify_from_inspector(s, terminal_id)
                        }
                    },
                ));
            }
            if let Some(primary) = primary_action {
                let (btn_key, btn_label, a11y_label) = match &primary {
                    DetailPrimaryAction::OpenTab(_) => {
                        ("subagent-inspector-open-tab", "Open Tab", "Open tab")
                    }
                    DetailPrimaryAction::OpenChecks(_) => (
                        "subagent-inspector-open-checks",
                        "Open Checks",
                        "Open Checks panel",
                    ),
                };
                actions = actions.child(
                    row()
                        .key(btn_key)
                        .role("button")
                        .label(a11y_label)
                        .focusable(true)
                        .h(28.0)
                        .px(10.0)
                        .shrink_by(0.0)
                        .center_y()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent)
                        .hover(p.accent.alpha(0.88))
                        .on_press(move |s: &mut AppState, tx: &mut Tx| match &primary {
                            DetailPrimaryAction::OpenTab(tid) => jump_to_tab_and_close(s, tid, tx),
                            DetailPrimaryAction::OpenChecks(tid) => {
                                open_checks_for_verify_and_close(s, tid, tx)
                            }
                        })
                        .child(
                            text(btn_label)
                                .font(TextStyle::new(11.5, 600.0))
                                .color(p.on_accent)
                                .a11y_hidden(),
                        ),
                );
            }

            row()
                .w_full()
                .h(42.0)
                .px(16.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    el().key("subagent-inspector-back")
                        .role("button")
                        .label("Back to list")
                        .focusable(true)
                        .h(28.0)
                        .px(8.0)
                        .shrink_by(0.0)
                        .center()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.bg_raised)
                        .hover(p.bg_hover)
                        .on_press(|s: &mut AppState, tx: &mut Tx| {
                            return_to_inspector_list(s, tx);
                        })
                        .child(
                            text("Back · Esc")
                                .font(TextStyle::new(11.0, 500.0).mono())
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                )
                .child(
                    text(title)
                        .font(TextStyle::new(13.0, 600.0))
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0)
                        .truncate(),
                )
                .child(actions)
        }
    };

    let content = match state.subagent_inspector.mode {
        SubagentInspectorMode::List => {
            let mut sub_rows: Vec<(usize, &InspectorItem)> = Vec::new();
            let mut bg_rows: Vec<(usize, &InspectorItem)> = Vec::new();
            let mut verify_rows: Vec<(usize, &InspectorItem)> = Vec::new();
            let mut cli_rows: Vec<(usize, &InspectorItem)> = Vec::new();
            for (idx, item) in state.subagent_inspector.items.iter().enumerate() {
                match item.section() {
                    InspectorSection::Subagents => sub_rows.push((idx, item)),
                    InspectorSection::BgJobs => bg_rows.push((idx, item)),
                    InspectorSection::Verify => verify_rows.push((idx, item)),
                    InspectorSection::ChildSessions => cli_rows.push((idx, item)),
                }
            }
            let mut list = col()
                .key("subagent-inspector-list")
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .padding(16.0)
                .gap(14.0)
                .instant_changes()
                .scroll(ScrollSpec::default());
            if sub_rows.is_empty()
                && bg_rows.is_empty()
                && verify_rows.is_empty()
                && cli_rows.is_empty()
            {
                list = list.child(
                    empty_card(
                        "No subagents, commands, or sessions",
                        "Background subagents, commands, checks, and delegated CLI sessions in this project appear here.",
                        p,
                    )
                    .key("subagent-inspector-empty"),
                );
            } else {
                if !sub_rows.is_empty() {
                    list = list.child(inspector_section(
                        "subagent-inspector-section-subagents",
                        "SUBAGENTS",
                        &sub_rows,
                        state,
                        now_ms,
                        p,
                    ));
                }
                if !bg_rows.is_empty() {
                    list = list.child(inspector_section(
                        "subagent-inspector-section-bg-jobs",
                        "BACKGROUND COMMANDS",
                        &bg_rows,
                        state,
                        now_ms,
                        p,
                    ));
                }
                if !verify_rows.is_empty() {
                    list = list.child(inspector_section(
                        "subagent-inspector-section-verify",
                        "VERIFICATION",
                        &verify_rows,
                        state,
                        now_ms,
                        p,
                    ));
                }
                if !cli_rows.is_empty() {
                    list = list.child(inspector_section(
                        "subagent-inspector-section-clis",
                        "CHILD & DELEGATED CLIS",
                        &cli_rows,
                        state,
                        now_ms,
                        p,
                    ));
                }
            }
            list
        }
        SubagentInspectorMode::Detail => detail_body_view(state, p),
    };

    let hint_text = match state.subagent_inspector.mode {
        SubagentInspectorMode::List => {
            if let Some(sel) = state.subagent_inspector.selected_item()
                && sel.can_stop(&state.subagent_inspector.stop_requested_bg_keys)
            {
                if sel.verify_tab_id().is_some() {
                    "Up/Down Select  ·  Enter Inspect  ·  x Cancel  ·  r Refresh  ·  Esc Close"
                } else {
                    "Up/Down Select  ·  Enter Inspect  ·  x Stop  ·  r Refresh  ·  Esc Close"
                }
            } else {
                "Up/Down Select  ·  Enter Inspect  ·  r Refresh  ·  Esc Close"
            }
        }
        SubagentInspectorMode::Detail => {
            if let Some(it) = state.subagent_inspector.detail_item() {
                let active = it.is_active();
                if it.live_tab_id().is_some() {
                    if active {
                        "Up/Down Scroll  ·  Left/Right Switch  ·  Enter Open tab  ·  f Follow  ·  r Refresh  ·  Esc Back"
                    } else {
                        "Up/Down Scroll  ·  Left/Right Switch  ·  Enter Open tab  ·  r Refresh  ·  Esc Back"
                    }
                } else if it.verify_tab_id().is_some() {
                    if it.can_stop(&state.subagent_inspector.stop_requested_bg_keys) {
                        "Up/Down Scroll  ·  Left/Right Switch  ·  Enter Open checks  ·  x Cancel  ·  f Follow  ·  Esc Back"
                    } else {
                        "Up/Down Scroll  ·  Left/Right Switch  ·  Enter Open checks  ·  r Refresh  ·  Esc Back"
                    }
                } else if it.can_stop(&state.subagent_inspector.stop_requested_bg_keys) {
                    "Up/Down Scroll  ·  Left/Right Switch  ·  x Stop  ·  f Follow  ·  r Refresh  ·  Esc Back"
                } else if active {
                    "Up/Down Scroll  ·  Left/Right Switch  ·  f Follow  ·  r Refresh  ·  Esc Back"
                } else {
                    "Up/Down Scroll  ·  Left/Right Switch  ·  r Refresh  ·  Esc Back"
                }
            } else {
                "Up/Down Scroll  ·  Left/Right Switch  ·  r Refresh  ·  Esc Back"
            }
        }
    };

    let footer = row()
        .w_full()
        .h(30.0)
        .px(16.0)
        .center_y()
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.45))
        .child(
            text(hint_text)
                .font(TextStyle::new(11.0, 400.0).mono())
                .color(p.text_dim.alpha(0.75))
                .truncate(),
        )
        .child(spacer());

    let modal_w = (state.window_span[0] - 80.0).clamp(440.0, 740.0);
    let modal_h = (state.window_span[1] - 120.0).clamp(320.0, 580.0);

    let card = col()
        .key("subagent-inspector")
        .role("dialog")
        .label("Subagents and sessions inspector")
        .focusable(true)
        .autofocus()
        .modal_tx(true, |s: &mut AppState, tx: &mut Tx| {
            close_inspector_and_restore_focus(s, tx);
        })
        .modal_scope("app-modal-host")
        .on_key_preview(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| {
            handle_inspector_key(s, ev, tx)
        })
        .on_key(|s: &mut AppState, ev: &KeyEvent, tx: &mut Tx| handle_inspector_key(s, ev, tx))
        .w(modal_w)
        .h(modal_h)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(content)
        .child(footer);

    Some(
        el().key("subagent-inspector-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(p.bg.alpha(0.65))
            .child(card),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use rune::{Key, KeyEvent};
    use selt_shared::subagent_wire::{
        SUBAGENT_TASK_VERSION, SubagentTaskFile, append_subagent_trace_event,
        subagent_live_file_name, write_subagent_marker, write_subagent_task_file,
    };
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    use super::*;
    use crate::tests::{temp_dir, test_runtime_with};

    #[test]
    fn subagent_inspector_keyboard_navigation_detail_switch_and_esc_back_exit() {
        let data_dir = temp_dir("sub-inspector-data");
        let proj_dir = temp_dir("sub-inspector-proj");
        let events_dir = temp_dir("sub-inspector-events");
        fs::create_dir_all(&proj_dir).unwrap();
        fs::create_dir_all(&events_dir).unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
        state.open_project_dir(&proj_dir).unwrap();

        let parent_tid = state.terminals.seed_demo_tab("agent", b"parent ready\r\n");
        let child_tid = state
            .terminals
            .seed_demo_tab("codex", b"codex child output line 1\r\n");

        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
            tab.title = "Lead Agent".to_string();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some("sess-lead".to_string()),
                session_file: None,
            };
        }
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
            tab.title = "Codex Worker".to_string();
            tab.kind = TerminalTabKind::ExternalCli {
                id: "codex".to_string(),
                label: "Codex".to_string(),
                program: "codex".to_string(),
                session_id: Some("codex-child-1".to_string()),
            };
            tab.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: parent_tid.clone(),
                session_id: Some("sess-lead".to_string()),
                notify_on_settle: true,
            });
        }
        let parent_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == parent_tid)
            .unwrap();
        state.activate_terminal_tab(parent_idx);

        // Seed a live background subagent for parent_tid with sidecar tool call and trace event.
        write_subagent_task_file(
            &events_dir,
            &SubagentTaskFile {
                version: SUBAGENT_TASK_VERSION,
                run_id: "bg-1".to_string(),
                task: "Audit parser edge cases".to_string(),
                brief: "Check UTF-8 boundaries in parser".to_string(),
                resume_run_id: None,
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-5".to_string(),
                protocol: "anthropic-messages".to_string(),
                effort: "medium".to_string(),
                paths: vec!["src/parser.rs".to_string()],
                permission_mode: "ask".to_string(),
                read_only: true,
                parent_terminal_id: parent_tid.clone(),
                cwd: proj_dir.to_string_lossy().into_owned(),
                depth: 1,
                user_requested: false,
                created_at: 2_000,
            },
        )
        .unwrap();
        write_subagent_marker(
            &events_dir,
            subagent_live_file_name(&parent_tid, "bg-1").as_deref(),
        );
        fs::write(
            events_dir.join(format!("{parent_tid}-bg-1.jsonl")),
            concat!(
                r#"{"type":"tool_start","name":"read_file","path":"src/parser.rs"}"#,
                "\n",
                r#"{"type":"tool_end","name":"read_file","ok":true,"path":"src/parser.rs"}"#,
                "\n"
            ),
        )
        .unwrap();
        append_subagent_trace_event(
            &events_dir,
            &parent_tid,
            "bg-1",
            "assistant",
            None,
            "Verified UTF-8 slicing on multi-byte lines.",
            None,
        );

        let mut rt = test_runtime_with(state);
        rt.frame(1.0 / 60.0);

        // Footer strip shows the delegated child session and opens the inspector on click.
        assert!(rt.presented("activity-subagent-strip").is_some());
        rt.click("activity-subagent-strip");
        rt.frame(1.0 / 60.0);

        assert_eq!(rt.state.active_modal, ActiveModal::SubagentInspector);
        assert!(rt.state.subagent_inspector.open);
        assert_eq!(
            rt.state.subagent_inspector.mode,
            SubagentInspectorMode::List
        );
        assert_eq!(rt.state.subagent_inspector.items.len(), 2);
        assert_eq!(rt.state.subagent_inspector.selected, 0);
        assert!(rt.presented("subagent-inspector").is_some());

        // Down selects child CLI, Up returns to background subagent.
        rt.key(KeyEvent::from(Key::Down));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.subagent_inspector.selected, 1);

        rt.key(KeyEvent::from(Key::Up));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.subagent_inspector.selected, 0);

        // Enter drills into background subagent detail view.
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.subagent_inspector.mode,
            SubagentInspectorMode::Detail
        );
        assert!(matches!(
            rt.state.subagent_inspector.detail,
            Some(InspectorDetailPayload::Subagent(ref d))
                if d.summary.run_id == "bg-1" && !d.events.is_empty()
        ));

        // Right switches directly to sibling child CLI transcript in Detail view.
        rt.key(KeyEvent::from(Key::Right));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.subagent_inspector.selected, 1);
        assert!(matches!(
            rt.state.subagent_inspector.detail,
            Some(InspectorDetailPayload::Transcript { ref raw_text, .. })
                if raw_text.contains("codex child output line 1")
        ));

        // First Esc steps back to List mode.
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.subagent_inspector.mode,
            SubagentInspectorMode::List
        );
        assert!(rt.state.subagent_inspector.open);

        // Second Esc closes the inspector cleanly.
        rt.key(KeyEvent::from(Key::Escape));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.subagent_inspector.open);
        assert_eq!(rt.state.active_modal, ActiveModal::None);

        // Reopen via command, navigate to child CLI, Enter to Detail, Enter again to jump to tab.
        rt.update(|s, tx| s.run_command("inspect-subagents", tx));
        rt.frame(1.0 / 60.0);
        rt.key(KeyEvent::from(Key::Down));
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.subagent_inspector.mode,
            SubagentInspectorMode::Detail
        );
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.subagent_inspector.open);
        assert_eq!(
            rt.state.terminals.active_tab().map(|t| t.id.as_str()),
            Some(child_tid.as_str())
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_dir);
        let _ = fs::remove_dir_all(&events_dir);
    }

    #[test]
    fn subagent_inspector_seals_shortcuts_pins_ended_detail_and_isolates_projects() {
        use std::fs;
        use std::sync::Arc;

        use selt_shared::subagent_wire::{
            SUBAGENT_TASK_VERSION, SubagentTaskFile, subagent_live_file_name,
            write_subagent_marker, write_subagent_task_file,
        };
        use selt_terminal::state::TerminalTabKind;

        let data_dir = temp_dir("sub-insp-seal-data");
        let proj_a = temp_dir("sub-insp-seal-proj-a");
        let proj_b = temp_dir("sub-insp-seal-proj-b");
        let events_dir = temp_dir("sub-insp-seal-events");
        fs::create_dir_all(&events_dir).unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
        state.open_project_dir(&proj_a).unwrap();
        let proj_a_key = state.active_project_key();

        let parent_a = state.terminals.seed_demo_tab("Agent A", b"a\r\n");
        let child_a1 = state.terminals.seed_demo_tab("Child A1", b"a1 output\r\n");
        let child_a2 = state.terminals.seed_demo_tab("Child A2", b"a2 output\r\n");
        for (tid, sid) in [
            (&parent_a, "sess-a"),
            (&child_a1, "sess-a1"),
            (&child_a2, "sess-a2"),
        ] {
            if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
                t.project_key = proj_a_key.clone();
                t.kind = TerminalTabKind::Agent {
                    session_id: Some(sid.into()),
                    session_file: None,
                };
            }
        }
        let parent_idx = state
            .terminals
            .tabs
            .iter()
            .position(|t| t.id == parent_a)
            .unwrap();
        state.terminals.activate_tab(parent_idx);

        write_subagent_task_file(
            &events_dir,
            &SubagentTaskFile {
                version: SUBAGENT_TASK_VERSION,
                run_id: "bg-a".to_string(),
                task: "Project A work".to_string(),
                brief: "Inspect project A".to_string(),
                resume_run_id: None,
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-5".to_string(),
                protocol: "anthropic-messages".to_string(),
                effort: "medium".to_string(),
                paths: vec![],
                permission_mode: "ask".to_string(),
                read_only: true,
                parent_terminal_id: parent_a.clone(),
                cwd: proj_a.to_string_lossy().into_owned(),
                depth: 1,
                user_requested: false,
                created_at: 3_000,
            },
        )
        .unwrap();
        write_subagent_marker(
            &events_dir,
            subagent_live_file_name(&parent_a, "bg-a").as_deref(),
        );

        let mut rt = test_runtime_with(state);
        rt.frame(1.0 / 60.0);

        // Open inspector in Project A: while list_loading is in flight WakeKey delay is None
        // (avoiding a 20 Hz spin), and once loaded it arms the 900 ms refresh cooldown.
        rt.state.bg_wake = Some(Arc::new(|| {}));
        rt.update(|s, tx| s.run_command("inspect-subagents", tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.subagent_inspector.list_loading);
        assert!(next_subagent_inspector_wake_delay(&rt.state).is_none());
        rt.state.subagent_inspector.list_loading = false;
        assert!(next_subagent_inspector_wake_delay(&rt.state).is_some());
        rt.state.bg_wake = None;
        rt.update(|s, _| refresh_inspector_list(s));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.subagent_inspector.items.len(), 3);

        // Modal seals Cmd+W and Ctrl+R (does not close modal or trigger bare 'r').
        let list_gen_before = rt.state.subagent_inspector.list_gen;
        let mut cmd_w = KeyEvent::from(Key::Text("w".into()));
        cmd_w.mods.cmd = true;
        rt.key(cmd_w);
        let mut ctrl_r = KeyEvent::from(Key::Text("r".into()));
        ctrl_r.mods.ctrl = true;
        rt.key(ctrl_r);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.subagent_inspector.open);
        assert_eq!(rt.state.subagent_inspector.list_gen, list_gen_before);

        // Enter Child A1 detail, then remove Child A1 tab; detail must stay pinned as
        // "Ended / Closed" and Enter must NOT jump to Child A2.
        rt.key(KeyEvent::from(Key::Down));
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert_eq!(
            rt.state.subagent_inspector.detail_item_key.as_deref(),
            Some(format!("tab-{child_a1}").as_str())
        );
        rt.state.terminals.tabs.retain(|t| t.id != child_a1);
        rt.update(|s, _| rebuild_inspector_items(s));
        rt.frame(1.0 / 60.0);
        assert!(rt.presented("subagent-inspector-ended-pill").is_some());
        assert!(rt.presented("subagent-inspector-open-tab").is_none());
        rt.key(KeyEvent::from(Key::Enter));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.subagent_inspector.open);
        assert_ne!(
            rt.state.terminals.active_tab().map(|t| t.id.as_str()),
            Some(child_a2.as_str())
        );

        // Matching-generation detail result with mismatched item_key still clears detail_loading.
        rt.state.subagent_inspector.detail_loading = true;
        let cur_gen = rt.state.subagent_inspector.detail_gen;
        apply_detail_result(
            &mut rt.state,
            InspectorDetailResult {
                generation: cur_gen,
                item_key: "stale-other-key".to_string(),
                result: Err("stale".to_string()),
            },
        );
        assert!(!rt.state.subagent_inspector.detail_loading);

        // Switching to empty Project B closes inspector and reveals zero Project A runs.
        rt.state.open_project_dir(&proj_b).unwrap();
        rt.state.select_project_index(1);
        assert!(!rt.state.subagent_inspector.open);
        rt.update(|s, tx| s.run_command("inspect-subagents", tx));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.subagent_inspector.items.is_empty());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj_a);
        let _ = fs::remove_dir_all(&proj_b);
        let _ = fs::remove_dir_all(&events_dir);
    }
}
