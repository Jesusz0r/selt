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

use std::collections::BTreeSet;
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
use selt_runtime::secret_vault::SecretRedactor;
use selt_shared::bg_jobs::{BgJobSummary, list_bg_jobs_for_terminals};
use selt_shared::subagent_inspector::{
    SubagentInspectDetail, SubagentInspectStatus, SubagentInspectSummary, SubagentTraceKind,
    list_subagent_runs_for_terminals, load_subagent_detail,
};
use selt_shared::subagent_wire::write_subagent_cancel_marker;
use selt_terminal::state::TerminalTabKind;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::bg_ops::LatestJobWorker;
use crate::copy_button::copy_text_button;
use crate::notifications::ToastTone;
use crate::plan_board_panel::format_elapsed_ago;
use crate::review_panel::{
    ButtonStyle, action_pill, empty_card, hairline_container, section_label,
};
use crate::schedules_runner::now_epoch_ms;
use crate::theme::SeltPalette;

const INSPECTOR_AUTO_REFRESH_MS: u64 = 900;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum SubagentInspectorMode {
    #[default]
    List,
    Detail,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InspectorItemKind {
    BackgroundSubagent {
        summary: SubagentInspectSummary,
        parent_title: String,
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
    ChildSession {
        terminal_id: String,
        session_id: Option<String>,
        title: String,
        cli_label: String,
        cli_id: Option<String>,
        model: Option<String>,
        busy: bool,
        exited: bool,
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
            InspectorItemKind::ChildSession { busy, exited, .. } => *busy && !*exited,
        }
    }

    pub(crate) fn is_subagent_section(&self) -> bool {
        matches!(
            self.kind,
            InspectorItemKind::BackgroundSubagent { .. }
                | InspectorItemKind::ExternalSubagent { .. }
        )
    }

    pub(crate) fn live_tab_id(&self) -> Option<&str> {
        match &self.kind {
            InspectorItemKind::ChildSession { terminal_id, .. }
            | InspectorItemKind::ExternalSubagent { terminal_id, .. } => Some(terminal_id.as_str()),
            InspectorItemKind::BackgroundSubagent { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InspectorDetailPayload {
    Subagent(Box<SubagentInspectDetail>),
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
    runs: Vec<SubagentInspectSummary>,
    bg_jobs: Vec<BgJobSummary>,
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
        runs,
        bg_jobs,
    }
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
    pub(crate) selected: usize,
    pub(crate) user_navigated: bool,
    pub(crate) list_loading: bool,
    pub(crate) detail_item_key: Option<String>,
    pub(crate) detail_item_snapshot: Option<InspectorItem>,
    pub(crate) detail: Option<InspectorDetailPayload>,
    pub(crate) detail_loading: bool,
    pub(crate) detail_error: Option<String>,
    pub(crate) detail_line_cursor: usize,
    pub(crate) last_refresh_at: Option<Instant>,
    list_gen: u64,
    detail_gen: u64,
    list_worker: LatestJobWorker<InspectorListJob, InspectorListResult>,
    detail_worker: LatestJobWorker<InspectorDetailJob, InspectorDetailResult>,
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
            selected: 0,
            user_navigated: false,
            list_loading: false,
            detail_item_key: None,
            detail_item_snapshot: None,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_line_cursor: 0,
            last_refresh_at: None,
            list_gen: 0,
            detail_gen: 0,
            list_worker: LatestJobWorker::new("selt-subagent-list", run_inspector_list_job),
            detail_worker: LatestJobWorker::new("selt-subagent-detail", run_inspector_detail_job),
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
        self.selected = 0;
        self.detail_item_key = None;
        self.detail_item_snapshot = None;
        self.detail = None;
        self.detail_error = None;
        self.detail_line_cursor = 0;
        self.last_refresh_at = None;
        self.list_gen = self.list_gen.wrapping_add(1);
        self.detail_gen = self.detail_gen.wrapping_add(1);
        self.list_worker.cancel();
        self.detail_worker.cancel();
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
                // Task block + events + optional result/error lines.
                1 + d.events.len()
                    + usize::from(d.result.is_some())
                    + usize::from(d.error.is_some())
            }
            Some(InspectorDetailPayload::Transcript { lines, .. }) => lines.len(),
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
    let (_active_proj, active_tid, _active_is_worldline, allowed_tids) = scoped_terminal_ids(state);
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
        subagent_items.push(InspectorItem {
            key: format!("sub-{}-{}", run.parent_terminal_id, run.run_id),
            kind: InspectorItemKind::BackgroundSubagent {
                summary: run.clone(),
                parent_title,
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

    // Sort: active terminal's active runs & external subagents first, then other active runs,
    // then finished runs ordered by newest created_at.
    subagent_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::BackgroundSubagent { summary, .. } => (
                usize::from(!summary.status.is_active()),
                usize::from(active_tid.as_deref() != Some(summary.parent_terminal_id.as_str())),
                0usize,
                std::cmp::Reverse(summary.created_at),
                it.key.as_str(),
            ),
            InspectorItemKind::ExternalSubagent { terminal_id, .. } => (
                0usize,
                usize::from(active_tid.as_deref() != Some(terminal_id.as_str())),
                1usize,
                std::cmp::Reverse(0),
                it.key.as_str(),
            ),
            _ => (2, 1, 2, std::cmp::Reverse(0), it.key.as_str()),
        };
        rank(a).cmp(&rank(b))
    });

    // Delegated child & sibling CLI / Agent tabs within the active project & Worldline scope.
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
        let is_direct_child = active_tid.as_deref().is_some()
            && tab.handoff_parent.as_ref().map(|p| p.terminal_id.as_str()) == active_tid.as_deref();
        let is_parent = active_parent_tid.as_deref() == Some(tab.id.as_str());
        session_items.push(InspectorItem {
            key: format!("tab-{}", tab.id),
            kind: InspectorItemKind::ChildSession {
                terminal_id: tab.id.clone(),
                session_id,
                title: state.secret_vault.redact_str(&tab.title),
                cli_label,
                cli_id,
                model,
                busy,
                exited: tab.exited_code.is_some(),
                is_direct_child,
                is_parent,
            },
        });
    }
    session_items.sort_by(|a, b| {
        let rank = |it: &InspectorItem| match &it.kind {
            InspectorItemKind::ChildSession {
                is_direct_child,
                busy,
                exited,
                title,
                ..
            } => (
                usize::from(!*is_direct_child),
                usize::from(!(*busy && !*exited)),
                title.clone(),
            ),
            _ => (1, 1, String::new()),
        };
        rank(a).cmp(&rank(b))
    });

    let mut all = Vec::with_capacity(subagent_items.len() + session_items.len());
    all.extend(subagent_items);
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
    load_detail_for_item(state, &item);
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
            if let InspectorDetailPayload::Subagent(ref d) = payload {
                if let Some(cached) = state.subagent_inspector.cached_runs.iter_mut().find(|r| {
                    r.parent_terminal_id == d.summary.parent_terminal_id
                        && r.run_id == d.summary.run_id
                }) {
                    *cached = d.summary.clone();
                }
                rebuild_inspector_items(state);
            }
            state.subagent_inspector.detail = Some(payload);
            state.subagent_inspector.detail_error = None;
        }
        Err(err) => {
            state.subagent_inspector.detail_error = Some(err);
        }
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
    if !state.subagent_inspector.open
        || state.bg_wake.is_none()
        || state.subagent_inspector.list_loading
        || state.subagent_inspector.detail_loading
    {
        return None;
    }
    let interval = Duration::from_millis(INSPECTOR_AUTO_REFRESH_MS);
    match state.subagent_inspector.last_refresh_at {
        Some(last) => {
            let elapsed = last.elapsed();
            if elapsed >= interval {
                Some(Duration::from_millis(50))
            } else {
                Some(interval - elapsed)
            }
        }
        None => Some(Duration::from_millis(50)),
    }
}

pub(crate) fn poll_subagent_inspector(state: &mut AppState) -> bool {
    let mut changed = false;
    for res in state.subagent_inspector.list_worker.drain() {
        if res.generation == state.subagent_inspector.list_gen {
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
                if let Some(InspectorItemKind::BackgroundSubagent { summary, .. }) =
                    state.subagent_inspector.selected_item().map(|i| &i.kind)
                    && summary.status.is_active()
                {
                    let ptid = summary.parent_terminal_id.clone();
                    let rid = summary.run_id.clone();
                    let created_at = summary.created_at;
                    stop_subagent_from_inspector(state, &ptid, &rid, created_at);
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
                step_detail_scroll(state, 3, tx);
            }
            Key::Up => {
                step_detail_scroll(state, -3, tx);
            }
            Key::Text(s) if s == "j" => {
                step_detail_scroll(state, 3, tx);
            }
            Key::Text(s) if s == "k" => {
                step_detail_scroll(state, -3, tx);
            }
            Key::PageDown => {
                step_detail_scroll(state, 12, tx);
            }
            Key::PageUp => {
                step_detail_scroll(state, -12, tx);
            }
            Key::Home => {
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
            Key::Enter => {
                if let Some(tid) = state
                    .subagent_inspector
                    .detail_item()
                    .and_then(|it| it.live_tab_id())
                    .map(ToString::to_string)
                {
                    jump_to_tab_and_close(state, &tid, tx);
                }
            }
            Key::Text(s) if s.eq_ignore_ascii_case("x") => {
                if let Some(InspectorItemKind::BackgroundSubagent { summary, .. }) =
                    state.subagent_inspector.detail_item().map(|i| &i.kind)
                    && summary.status.is_active()
                {
                    let ptid = summary.parent_terminal_id.clone();
                    let rid = summary.run_id.clone();
                    let created_at = summary.created_at;
                    stop_subagent_from_inspector(state, &ptid, &rid, created_at);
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

fn step_detail_scroll(state: &mut AppState, delta: isize, tx: &mut Tx) {
    let total = state.subagent_inspector.detail_line_count();
    if total == 0 {
        return;
    }
    let next = (state.subagent_inspector.detail_line_cursor as isize + delta)
        .clamp(0, (total - 1) as isize) as usize;
    state.subagent_inspector.detail_line_cursor = next;
    tx.scroll_into_view_in(
        "subagent-inspector-detail-scroll",
        format!("subagent-inspector-detail-line-{next}"),
    );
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

fn list_row(
    idx: usize,
    item: &InspectorItem,
    is_selected: bool,
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let (
        title,
        subtitle,
        kind_badge,
        kind_fg,
        kind_bg,
        status_label,
        status_fg,
        status_bg,
        is_live,
        age,
    ) = match &item.kind {
        InspectorItemKind::BackgroundSubagent {
            summary,
            parent_title,
        } => {
            let (st_lbl, st_fg, st_bg) = status_colors(summary.status, p);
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
                st_lbl.to_string(),
                st_fg,
                st_bg,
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
                "Running".to_string(),
                p.accent,
                p.accent.alpha(0.14),
                true,
                None,
            )
        }
        InspectorItemKind::ChildSession {
            title,
            cli_label,
            model,
            busy,
            exited,
            is_direct_child,
            is_parent,
            ..
        } => {
            let (st_lbl, st_fg, st_bg) = if *exited {
                ("Exited", p.text_dim, p.bg_raised)
            } else if *busy {
                ("Working", p.accent, p.accent.alpha(0.14))
            } else {
                ("Idle", p.green, p.green.alpha(0.12))
            };
            let rel = if *is_direct_child {
                "Delegated child"
            } else if *is_parent {
                "Parent session"
            } else {
                "Project session"
            };
            let sub = match model.as_deref() {
                Some(m) => format!("{rel} · {m}"),
                None => rel.to_string(),
            };
            (
                title.clone(),
                sub,
                cli_label.clone(),
                p.purple,
                p.purple.alpha(0.14),
                st_lbl.to_string(),
                st_fg,
                st_bg,
                *busy && !*exited,
                None,
            )
        }
    };

    let mut meta_right = row().shrink_by(0.0).center_y().gap(6.0);
    if let Some(age_str) = age {
        meta_right = meta_right.child(
            text(age_str)
                .font(TextStyle::new(11.0, 400.0).mono())
                .color(p.text_dim.alpha(0.7))
                .shrink_by(0.0)
                .a11y_hidden(),
        );
    }
    meta_right = meta_right
        .child(
            el().h(18.0)
                .px(6.0)
                .shrink_by(0.0)
                .center()
                .radius(4.0)
                .fill(kind_bg)
                .child(
                    text(kind_badge)
                        .font(TextStyle::new(10.5, 600.0).mono())
                        .color(kind_fg)
                        .a11y_hidden(),
                ),
        )
        .child(
            el().h(18.0)
                .px(7.0)
                .shrink_by(0.0)
                .center()
                .radius(999.0)
                .fill(status_bg)
                .child(
                    text(status_label)
                        .font(TextStyle::new(10.5, 500.0))
                        .color(status_fg)
                        .a11y_hidden(),
                ),
        );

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
        .hover(p.bg_hover)
        .on_press(move |s: &mut AppState, tx: &mut Tx| {
            s.subagent_inspector.selected = idx;
            s.subagent_inspector.user_navigated = true;
            enter_selected_inspector_detail(s, tx);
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
    selected: usize,
    now_ms: u64,
    p: SeltPalette,
) -> El {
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
        group = group.child(list_row(*idx, item, *idx == selected, now_ms, p));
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
                format!("Task:\n{}", d.brief),
            ];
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
        InspectorDetailPayload::Transcript { raw_text, .. } => raw_text.clone(),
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
        let msg = if state.subagent_inspector.detail_loading {
            "Loading live output…"
        } else {
            "No output captured yet."
        };
        return body.child(empty_card(msg, "Press r to refresh.", p));
    };

    match payload {
        InspectorDetailPayload::Subagent(d) => {
            let mut line_idx = 0usize;
            let mut meta = row().w_full().min_w(0.0).center_y().gap(8.0).flex_wrap();
            meta = meta.child(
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
                meta = meta.child(
                    el().h(18.0)
                        .px(6.0)
                        .center()
                        .radius(4.0)
                        .fill(p.bg_raised)
                        .child(
                            text("Read-only")
                                .font(TextStyle::new(10.5, 500.0))
                                .color(p.text_dim),
                        ),
                );
            }
            body = body.child(meta);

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
                        ),
                );
            }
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
            body = body.child(transcript_box);
        }
    }

    body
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
                            text("Subagents & Child Sessions")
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
                        .h(22.0)
                        .px(7.0)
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
            let (title, stop_target, open_tab_target) = match pinned.map(|s| &s.kind) {
                Some(InspectorItemKind::BackgroundSubagent { summary, .. }) => {
                    let stop = (!item_gone && summary.status.is_active()).then(|| {
                        (
                            summary.parent_terminal_id.clone(),
                            summary.run_id.clone(),
                            summary.created_at,
                        )
                    });
                    (format!("Subagent {}", summary.run_id), stop, None)
                }
                Some(InspectorItemKind::ExternalSubagent {
                    terminal_id,
                    subagent_id,
                    cli_label,
                    ..
                }) => (
                    format!("{cli_label} · {subagent_id}"),
                    None,
                    (!item_gone).then(|| terminal_id.clone()),
                ),
                Some(InspectorItemKind::ChildSession {
                    terminal_id,
                    title,
                    cli_label,
                    ..
                }) => (
                    format!("{title} · {cli_label}"),
                    None,
                    (!item_gone).then(|| terminal_id.clone()),
                ),
                None => ("Inspector".to_string(), None, None),
            };

            let mut actions = row().shrink_by(0.0).center_y().gap(6.0);
            if item_gone {
                actions = actions.child(
                    row()
                        .key("subagent-inspector-ended-pill")
                        .h(22.0)
                        .px(8.0)
                        .shrink_by(0.0)
                        .center_y()
                        .radius(radius::SM)
                        .fill(p.bg_raised)
                        .child(
                            text("Ended / Closed")
                                .font(TextStyle::new(11.0, 500.0))
                                .color(p.text_dim),
                        ),
                );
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
            if let Some((parent_tid, run_id, created_at)) = stop_target {
                actions = actions.child(action_pill(
                    "subagent-inspector-stop",
                    "Stop",
                    ButtonStyle::Tinted(p.red),
                    p,
                    move |s| {
                        stop_subagent_from_inspector(s, &parent_tid, &run_id, created_at);
                    },
                ));
            }
            if let Some(tab_tid) = open_tab_target {
                actions = actions.child(
                    row()
                        .key("subagent-inspector-open-tab")
                        .role("button")
                        .label("Open tab")
                        .focusable(true)
                        .h(26.0)
                        .px(10.0)
                        .shrink_by(0.0)
                        .center_y()
                        .radius(radius::SM)
                        .cursor(Cursor::Pointer)
                        .fill(p.accent)
                        .hover(p.accent.alpha(0.88))
                        .on_press(move |s: &mut AppState, tx: &mut Tx| {
                            jump_to_tab_and_close(s, &tab_tid, tx);
                        })
                        .child(
                            text("Open Tab")
                                .font(TextStyle::new(11.5, 600.0))
                                .color(p.bg)
                                .a11y_hidden(),
                        ),
                );
            }

            row()
                .w_full()
                .h(42.0)
                .px(14.0)
                .center_y()
                .gap(8.0)
                .fill(p.bg_panel)
                .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
                .child(
                    el().key("subagent-inspector-back")
                        .role("button")
                        .label("Back to list")
                        .focusable(true)
                        .h(24.0)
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
            let mut cli_rows: Vec<(usize, &InspectorItem)> = Vec::new();
            for (idx, item) in state.subagent_inspector.items.iter().enumerate() {
                if item.is_subagent_section() {
                    sub_rows.push((idx, item));
                } else {
                    cli_rows.push((idx, item));
                }
            }
            let mut list = col()
                .key("subagent-inspector-list")
                .w_full()
                .grow(1.0)
                .min_w(0.0)
                .min_h(0.0)
                .padding(14.0)
                .gap(14.0)
                .instant_changes()
                .scroll(ScrollSpec::default());
            if sub_rows.is_empty() && cli_rows.is_empty() {
                list = list.child(
                    empty_card(
                        "No subagents or child sessions",
                        "Background subagents and delegated CLI tabs in this project appear here.",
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
                        state.subagent_inspector.selected,
                        now_ms,
                        p,
                    ));
                }
                if !cli_rows.is_empty() {
                    list = list.child(inspector_section(
                        "subagent-inspector-section-clis",
                        "CHILD & DELEGATED CLIS",
                        &cli_rows,
                        state.subagent_inspector.selected,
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
            if matches!(
                state.subagent_inspector.selected_item().map(|i| &i.kind),
                Some(InspectorItemKind::BackgroundSubagent { summary, .. })
                    if summary.status.is_active()
            ) {
                "Up/Down Select  ·  Enter Inspect  ·  x Stop  ·  r Refresh  ·  Esc Close"
            } else {
                "Up/Down Select  ·  Enter Inspect  ·  r Refresh  ·  Esc Close"
            }
        }
        SubagentInspectorMode::Detail => {
            if state
                .subagent_inspector
                .detail_item()
                .and_then(|it| it.live_tab_id())
                .is_some()
            {
                "Up/Down Scroll  ·  Left/Right Switch  ·  Enter Open tab  ·  r Refresh  ·  Esc Back"
            } else if matches!(
                state.subagent_inspector.detail_item().map(|i| &i.kind),
                Some(InspectorItemKind::BackgroundSubagent { summary, .. })
                    if summary.status.is_active()
            ) {
                "Up/Down Scroll  ·  Left/Right Switch  ·  x Stop  ·  r Refresh  ·  Esc Back"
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

    let modal_w = (state.window_span[0] - 80.0).clamp(440.0, 720.0);
    let modal_h = (state.window_span[1] - 120.0).clamp(320.0, 580.0);

    let card = col()
        .key("subagent-inspector")
        .role("dialog")
        .label("Subagents and child sessions inspector")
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
            .fill(Color::srgba(0x0000_0078))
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
