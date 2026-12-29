//! SubagentHost supervision, Plan Board worker dispatch, `/plan` extraction,
//! child-to-parent approval relay, Verify-gated finalization, and ScheduleRunner
//! polling (`v0.1.80:electron/{subagents,plan-board,scheduler}.ts`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_shared::now_ms;

use selt_runtime::cli_server::{CliControlResponse, PendingCliCommand};
use selt_runtime::external_cli::ExternalCli;
use selt_runtime::plan_board::{
    BoardSessionStatus, MAX_BOARD_SESSION_PATHS, MAX_PLAN_TASKS, PlanTask, PlanTaskState,
    SCHEDULE_TICK_MS, dispatch_worker_model, finalize_plan_tasks, format_dispatch_briefing,
    merge_plan_with_external_tasks, parse_plan_tasks, pick_dispatch_tasks_indexed,
    resolve_plan_task_selector, settle_dispatch_task,
};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
use selt_runtime::verify::VerifyState;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::session_inbox::{SessionInboxKind, SessionInboxMessage};
use selt_shared::subagent_approval::{list_pending_approvals, write_approval_response};
use selt_shared::subagent_wire::SubagentOutcome;
use serde_json::{Value, json};

const MAX_RECENT_SESSION_SENDS: usize = 32;
const SESSION_SEND_DEDUPE_TTL: Duration = Duration::from_secs(60);

use crate::app::{ActivePane, AppState};
use crate::notifications::ToastTone;

#[derive(Clone, Debug)]
pub(crate) struct DispatchedWorker {
    pub(crate) project_key: String,
    pub(crate) owner_terminal_id: Option<String>,
    pub(crate) paths: Vec<String>,
    pub(crate) tool_outcomes: BTreeMap<String, bool>,
}

fn plan_task_matches_dispatched(slot: &PlanTask, task: &PlanTask) -> bool {
    if let Some(ref id) = task.id {
        slot.id.as_deref() == Some(id.as_str())
    } else {
        slot.text == task.text
    }
}

struct DispatchedWorkerChild {
    terminal_id: String,
    session_id: Option<String>,
    title: String,
    target: String,
}

struct DispatchPlanOutcome {
    spawned: Vec<DispatchedWorkerChild>,
    fallback: Vec<(usize, PlanTask)>,
}

/// Build the `dispatch-roster` board note delivered to earlier sibling
/// workers after a batch dispatch. System-authored, so it carries an
/// explicit `Selt` title instead of rendering as an anonymous sender.
pub(crate) fn dispatch_roster_inbox_message(body: String) -> SessionInboxMessage {
    let mut msg = SessionInboxMessage::new(SessionInboxKind::BoardNote, body);
    msg.topic = Some("dispatch-roster".to_string());
    msg.from_title = Some("Selt".to_string());
    msg.hop = 0;
    msg.from_terminal_id = None;
    msg
}

pub(crate) fn resolve_core_agent_binary() -> PathBuf {
    if let Some(env_bin) = std::env::var_os("SELT_CORE_BIN").filter(|v| !v.is_empty()) {
        return PathBuf::from(env_bin);
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("selt-agent");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("selt-agent")
}

pub(crate) fn default_subagent_host() -> SubagentHost {
    SubagentHost::new(SubagentHostConfig::new(resolve_core_agent_binary()))
}

impl AppState {
    pub(crate) fn sync_plan_scheduler(&mut self) {
        self.plan_board_ui
            .scheduler
            .sync_tasks(&self.plan_board_ui.tasks, now_ms());
    }

    pub(crate) fn toggle_plan_scheduler(&mut self) {
        self.plan_board_ui.scheduler.enabled = !self.plan_board_ui.scheduler.enabled;
    }

    pub(crate) fn release_agent_lease(&mut self, terminal_id: &str) {
        if let Some(lease) = self.plan_board_ui.agent_leases.remove(terminal_id) {
            self.leases.release(&lease);
        }
    }

    pub(crate) fn handle_sidecar_workflow_event(&mut self, ev: &SidecarEvent) {
        match &ev.kind {
            SidecarEventKind::AgentStart { .. } => {
                self.plan_board_ui
                    .external_deferred_settle_outcome
                    .remove(&ev.terminal_id);
                let root = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == ev.terminal_id)
                    .and_then(|t| {
                        self.workspace
                            .projects()
                            .iter()
                            .find(|p| p.storage_key == t.project_key)
                            .map(|p| p.root.clone())
                    })
                    .or_else(|| self.active_root());
                if let Some(root) = root {
                    let owner = format!("agent:{}", ev.terminal_id);
                    if let Ok(lease) = self.leases.acquire(&root, &owner) {
                        self.plan_board_ui
                            .agent_leases
                            .insert(ev.terminal_id.clone(), lease);
                    }
                }
                if let Some(entry) = self
                    .plan_board_ui
                    .board_sessions
                    .iter_mut()
                    .find(|s| s.terminal_id == ev.terminal_id)
                {
                    entry.status = BoardSessionStatus::Working;
                    entry.waiting_on_tasks.clear();
                }
                self.clear_plan_wait_registration(&ev.terminal_id);
            }
            SidecarEventKind::Plan { text } => {
                if self.worldlines.is_candidate_terminal(&ev.terminal_id) {
                    return;
                }
                let tab_proj = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == ev.terminal_id)
                    .map(|t| t.project_key.clone())
                    .unwrap_or_else(|| self.active_project_key());
                let root = self.project_root_for_key(&tab_proj);
                let parsed = parse_plan_tasks(text, root.as_deref());
                if !parsed.is_empty() {
                    let count = parsed.len();
                    let existing = self.tasks_for_project(&tab_proj);
                    let merged = merge_plan_with_external_tasks(parsed, existing, MAX_PLAN_TASKS);
                    if tab_proj == self.active_project_key() {
                        self.plan_board_ui.tasks = merged;
                        self.plan_board_ui.source_file = Some("/plan".to_string());
                        self.sync_plan_scheduler();
                    } else {
                        self.plan_board_ui
                            .project_tasks
                            .insert(tab_proj, (Some("/plan".to_string()), merged));
                    }
                    self.push_toast(
                        ToastTone::Info,
                        format!("Plan Board updated from /plan ({count} tasks)"),
                    );
                }
            }
            SidecarEventKind::SubagentSpawn {
                run_id, task_file, ..
            } => {
                let Some(events_dir) = self.terminals.events_dir().cloned() else {
                    return;
                };
                let parent_tab = self.terminals.tabs.iter().find(|t| t.id == ev.terminal_id);
                let proj_key = parent_tab
                    .map(|t| t.project_key.clone())
                    .unwrap_or_else(|| self.active_project_key());
                let root = parent_tab
                    .and_then(|t| {
                        self.workspace
                            .projects()
                            .iter()
                            .find(|p| p.storage_key == t.project_key)
                            .map(|p| p.root.clone())
                            .or_else(|| (!t.cwd.as_os_str().is_empty()).then(|| t.cwd.clone()))
                    })
                    .or_else(|| self.active_root());
                let Some(root) = root else {
                    return;
                };
                let is_worldline = self.worldlines.is_candidate_terminal(&ev.terminal_id);
                let parent_perm = self
                    .terminals
                    .activity
                    .activity_for(&ev.terminal_id)
                    .and_then(|a| a.permission_mode);
                let auto_approve = parent_perm.unwrap_or(self.prefs.default_permissions)
                    == AgentPermissionMode::Always;
                let mut extra_env = BTreeMap::new();
                let perms_file = selt_runtime::permissions_store::permissions_file_path(
                    self.workspace.data_dir(),
                    &proj_key,
                );
                extra_env.insert(
                    "SELT_PERMISSIONS_FILE".to_string(),
                    perms_file.to_string_lossy().into_owned(),
                );
                if !is_worldline {
                    extra_env.insert("SELT_PROJECT_KEY".to_string(), proj_key.clone());
                }
                if !is_worldline
                    && let Some(task_fname) =
                        selt_shared::subagent_wire::subagent_task_file_name(&ev.terminal_id, run_id)
                    && let Ok(task_file_data) = selt_shared::subagent_wire::read_subagent_task_file(
                        &events_dir.join(task_fname),
                    )
                    && !task_file_data.paths.is_empty()
                {
                    if let Err(err) = self.plan_board_ui.project_claims.check_conflict(
                        &proj_key,
                        &ev.terminal_id,
                        Some(run_id),
                        &task_file_data.paths,
                    ) {
                        let msg = match err {
                            selt_runtime::project_claims::AcquireClaimError::Invalid(e) => e,
                            selt_runtime::project_claims::AcquireClaimError::Conflict(c) => {
                                format!(
                                    "path '{}' is claimed by '{}' ({})",
                                    c.path, c.held_by_title, c.held_by_terminal_id
                                )
                            }
                        };
                        selt_runtime::subagent_host::SubagentHost::reject_spawn(
                            &events_dir,
                            &ev.terminal_id,
                            run_id,
                            task_file_data.created_at,
                            &msg,
                        );
                        self.push_toast(
                            ToastTone::Warning,
                            format!("Subagent {run_id} rejected: {msg}"),
                        );
                        return;
                    }
                    let scope = selt_runtime::timeline::ReviewScope::Project(
                        selt_shared::project_keys::canonicalize_project_key(&proj_key),
                    );
                    for path in &task_file_data.paths {
                        self.timeline
                            .capture_baseline_for_scope(&scope, &root, path);
                    }
                }
                let board_ctx = if !is_worldline {
                    self.ensure_board_notes_loaded_for_project(&proj_key);
                    let effective_sessions = self.effective_board_sessions_for_project(&proj_key);
                    let plan_tasks = self.load_plan_tasks_for_project(&proj_key);
                    selt_runtime::plan_board::format_board_peers_context(
                        &effective_sessions,
                        &self.plan_board_ui.board_notes,
                        &plan_tasks,
                        &proj_key,
                        Some(&ev.terminal_id),
                    )
                } else {
                    None
                };
                if let Err(err) = self.plan_board_ui.subagent_host.handle_spawn(
                    &events_dir,
                    &ev.terminal_id,
                    run_id,
                    task_file,
                    &root,
                    is_worldline,
                    auto_approve,
                    extra_env,
                    board_ctx.as_deref(),
                ) {
                    self.push_toast(
                        ToastTone::Warning,
                        format!("Subagent {run_id} rejected: {err}"),
                    );
                } else if !is_worldline {
                    self.sync_subagent_project_claims(&ev.terminal_id, &proj_key);
                }
            }
            SidecarEventKind::SubagentCancel { run_id } => {
                self.plan_board_ui.subagent_host.kill_run(
                    &ev.terminal_id,
                    run_id,
                    "cancelled by parent",
                );
                if let Some(proj_key) = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == ev.terminal_id)
                    .map(|t| t.project_key.clone())
                    && !self.worldlines.is_candidate_terminal(&ev.terminal_id)
                {
                    self.sync_subagent_project_claims(&ev.terminal_id, &proj_key);
                }
            }
            SidecarEventKind::ToolEnd { name, ok, path } => {
                let is_external_tab = self
                    .terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == ev.terminal_id)
                    .is_some_and(|t| {
                        matches!(
                            t.kind,
                            selt_terminal::state::TerminalTabKind::ExternalCli { .. }
                        )
                    });
                if name == "bash" {
                    if is_external_tab {
                        let counts = self
                            .plan_board_ui
                            .external_handoff_bash_checks
                            .entry(ev.terminal_id.clone())
                            .or_default();
                        if *ok {
                            counts.0 = counts.0.saturating_add(1);
                        } else {
                            counts.1 = counts.1.saturating_add(1);
                        }
                    }
                } else if matches!(
                    name.as_str(),
                    "edit" | "edit_file" | "write_file" | "patch" | "delete_file" | "rename_file"
                ) {
                    if let Some(raw_p) = path.as_deref() {
                        let is_worldline_tab =
                            self.worldlines.is_candidate_terminal(&ev.terminal_id);
                        let (tab_proj, tab_root) = self
                            .terminals
                            .tabs
                            .iter()
                            .find(|t| t.id == ev.terminal_id)
                            .map(|t| {
                                let proj = t.project_key.clone();
                                let root = if is_worldline_tab {
                                    (!t.cwd.as_os_str().is_empty()).then(|| t.cwd.clone())
                                } else {
                                    self.workspace
                                        .projects()
                                        .iter()
                                        .find(|p| p.storage_key == proj)
                                        .map(|p| p.root.clone())
                                        .or_else(|| {
                                            (!t.cwd.as_os_str().is_empty()).then(|| t.cwd.clone())
                                        })
                                };
                                (Some(proj), root)
                            })
                            .unwrap_or((None, None));
                        let rel_opt =
                            Self::normalize_plan_rel_path_for_root(raw_p, tab_root.as_deref());
                        if *ok && !is_worldline_tab && !is_external_tab {
                            self.record_terminal_disk_edit_progress(
                                &ev.terminal_id,
                                rel_opt.as_slice(),
                                true,
                            );
                        }
                        let Some(rel) = rel_opt else {
                            return;
                        };
                        self.plan_board_ui
                            .terminal_tool_outcomes
                            .entry(ev.terminal_id.clone())
                            .or_default()
                            .insert(rel.clone(), *ok);
                        if *ok && is_external_tab {
                            let touched = self
                                .plan_board_ui
                                .external_handoff_touched
                                .entry(ev.terminal_id.clone())
                                .or_default();
                            if touched.len() < 128 && !touched.iter().any(|(p, _)| p == &rel) {
                                touched.push((rel.clone(), name == "write_file"));
                            }
                        }
                        let worker_prefix = format!("{}:", ev.terminal_id);
                        for (wid, worker) in self.plan_board_ui.workers.iter_mut() {
                            if !wid.starts_with(&worker_prefix) {
                                continue;
                            }
                            if worker
                                .paths
                                .iter()
                                .any(|p| rel == *p || rel.ends_with(&format!("/{p}")))
                            {
                                worker.tool_outcomes.insert(rel.clone(), *ok);
                            }
                        }
                        if *ok {
                            if !self.worldlines.is_candidate_terminal(&ev.terminal_id)
                                && let Some(proj) = tab_proj.as_deref()
                            {
                                let owner_title = self
                                    .terminals
                                    .tabs
                                    .iter()
                                    .find(|t| t.id == ev.terminal_id)
                                    .map(|t| t.title.clone())
                                    .unwrap_or_else(|| ev.terminal_id.clone());
                                if self.plan_board_ui.project_claims.record_auto_claim(
                                    proj,
                                    &ev.terminal_id,
                                    &owner_title,
                                    &rel,
                                    now_ms(),
                                ) {
                                    self.persist_project_claims(proj);
                                }
                            }
                            if let Some(entry) = self
                                .plan_board_ui
                                .board_sessions
                                .iter_mut()
                                .find(|s| s.terminal_id == ev.terminal_id)
                                && !entry.paths.iter().any(|p| p == &rel)
                                && entry.paths.len() < MAX_BOARD_SESSION_PATHS
                            {
                                entry.paths.push(rel.clone());
                            }
                            if !self.worldlines.is_candidate_terminal(&ev.terminal_id)
                                && let Some(proj) = tab_proj.as_deref()
                            {
                                self.mark_plan_progress_for_project(proj, &rel);
                            }
                        }
                    } else if *ok
                        && !is_external_tab
                        && !self.worldlines.is_candidate_terminal(&ev.terminal_id)
                    {
                        self.record_terminal_disk_edit_progress(&ev.terminal_id, &[], true);
                    }
                }
            }
            SidecarEventKind::AgentSettled { outcome, .. } => {
                self.release_agent_lease(&ev.terminal_id);
                let affected_claims = self
                    .plan_board_ui
                    .project_claims
                    .release_auto_claims_for_terminal(&ev.terminal_id);
                for pk in affected_claims {
                    self.persist_project_claims(&pk);
                }
                let outcome_str = outcome.as_deref().unwrap_or("success");
                let clean = outcome_str == "success";
                let interrupted = outcome_str == "interrupted";
                let matching: Vec<String> = self
                    .plan_board_ui
                    .workers
                    .keys()
                    .filter(|wid| wid.starts_with(&format!("{}:", ev.terminal_id)))
                    .cloned()
                    .collect();
                for wid in matching {
                    self.settle_dispatched_worker(&wid, clean, interrupted);
                }
                let notified_parent =
                    self.notify_handoff_parent_if_armed(&ev.terminal_id, outcome_str);
                if !notified_parent
                    && let Some(proj_key) = self
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == ev.terminal_id)
                        .map(|t| t.project_key.clone())
                {
                    self.maybe_cleanup_finished_project_collaboration(&proj_key);
                }
            }
            SidecarEventKind::AgentSettings {
                model,
                thinking_level,
                usage_totals,
                ..
            } => {
                if let Some(totals) = usage_totals
                    && !totals.is_empty()
                    && let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == ev.terminal_id)
                    && let Some(ref hp) = tab.handoff_parent
                {
                    let child_key = match &tab.kind {
                        selt_terminal::state::TerminalTabKind::Agent {
                            session_id: Some(sid),
                            ..
                        } if !sid.trim().is_empty() => sid.clone(),
                        _ => ev.terminal_id.clone(),
                    };
                    self.plan_board_ui
                        .delegated_usage_by_parent
                        .entry(hp.terminal_id.clone())
                        .or_default()
                        .insert(child_key, *totals);
                }
                let mut prefs_dirty = false;
                if let Some(raw_model) = model.as_deref().map(str::trim)
                    && let Some((prov, leaf)) = raw_model.split_once('/')
                    && !prov.is_empty()
                    && !leaf.is_empty()
                    && !raw_model.chars().any(char::is_control)
                {
                    let entry = selt_shared::preferences::RecentModel {
                        provider: prov.to_string(),
                        model: leaf.to_string(),
                    };
                    if self.prefs.recent_models.first() != Some(&entry) {
                        self.prefs.recent_models.retain(|m| m != &entry);
                        self.prefs.recent_models.insert(0, entry);
                        self.prefs.recent_models.truncate(12);
                        prefs_dirty = true;
                    }
                }
                if let Some(eff) = thinking_level.as_deref().map(str::trim)
                    && matches!(
                        eff,
                        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
                    )
                    && self.prefs.default_effort.as_deref() != Some(eff)
                {
                    self.prefs.default_effort = Some(eff.to_string());
                    prefs_dirty = true;
                }
                if prefs_dirty {
                    let _ = self.workspace.save_preferences(&self.prefs);
                }
                if model.is_some()
                    && let Some(tab_proj_key) = self
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == ev.terminal_id)
                        .map(|t| t.project_key.clone())
                {
                    crate::terminal_chooser::save_roster_for_project(self, &tab_proj_key);
                }
            }
            _ => {}
        }
    }

    pub(crate) fn poll_block_f_workflows(&mut self) -> bool {
        let mut changed = false;
        let mut attention_changed = false;

        if !self.plan_board_ui.markers_swept {
            self.plan_board_ui.markers_swept = true;
            if let Some(dir) = self.terminals.events_dir().cloned() {
                if self.bg_wake.is_some() {
                    std::thread::spawn(move || {
                        SubagentHost::sweep_stale_markers(&dir);
                    });
                } else {
                    SubagentHost::sweep_stale_markers(&dir);
                }
            }
            self.reap_stale_project_claims_ordered();
        }

        let settled = self
            .plan_board_ui
            .subagent_host
            .drain_settled_notifications();
        let any_subagent_settled = !settled.is_empty();
        for (parent_tid, res) in settled {
            let recorded_edits = self.record_settled_subagent_timeline_edits(&parent_tid, &res);
            if !res.touched.is_empty() || recorded_edits {
                self.verify
                    .invalidate_all("Subagent edited files after the last verify run.");
                self.refresh_review_hunks();
                if !self.worldlines.is_candidate_terminal(&parent_tid)
                    && self.terminals.tabs.iter().any(|t| t.id == parent_tid)
                {
                    let parent_root = self.terminal_project_root(&parent_tid);
                    let rel_paths: Vec<String> = res
                        .touched
                        .iter()
                        .filter_map(|raw| {
                            Self::normalize_plan_rel_path_for_root(raw, parent_root.as_deref())
                        })
                        .collect();
                    self.record_terminal_disk_edit_progress(&parent_tid, &rel_paths, true);
                }
            }
            if let Some(proj_key) = self
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == parent_tid)
                .map(|t| t.project_key.clone())
                && !self.worldlines.is_candidate_terminal(&parent_tid)
            {
                self.sync_subagent_project_claims(&parent_tid, &proj_key);
                self.refresh_git_review_status();
            } else if recorded_edits {
                self.refresh_git_review_status();
            }
            if res.outcome == SubagentOutcome::Failed {
                let detail = res.error.as_deref().unwrap_or("Subagent exited with error");
                let msg = format!("Subagent {} failed: {detail}", res.run_id);
                let dedup_key = format!("subagent-failed::{}", res.run_id);
                if !self.is_terminal_focused(&parent_tid) {
                    self.dispatch_sound_alert(selt_shared::preferences::SoundEvent::RunFailed);
                }
                self.push_actionable_toast(
                    ToastTone::Error,
                    "Subagent failed",
                    msg.clone(),
                    Some(dedup_key.clone()),
                    Some(crate::notifications::ToastAction::Terminal(
                        parent_tid.clone(),
                    )),
                );
                self.dispatch_os_notification(
                    &dedup_key,
                    "Selt · Subagent failed",
                    &msg,
                    Some(&parent_tid),
                );
            }
            self.plan_board_ui.pending_async_subagent_wakeups.push((
                parent_tid,
                res,
                Instant::now(),
            ));
            changed = true;
        }
        if any_subagent_settled {
            if self.subagent_inspector.open {
                crate::subagent_inspector::refresh_inspector_list(self);
            } else {
                crate::subagent_inspector::refresh_active_bg_job_counts(self);
            }
        }

        let exited_claim_owners: Vec<String> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                let worker_prefix = format!("{}:", t.id);
                let has_task_in = |tasks: &[PlanTask]| {
                    tasks.iter().any(|task| {
                        (task.state == PlanTaskState::Active
                            && (task.owner_terminal_id.as_deref() == Some(t.id.as_str())
                                || task
                                    .worker_id
                                    .as_deref()
                                    .is_some_and(|w| w.starts_with(&worker_prefix))))
                            || task.reviewer_terminal_id.as_deref() == Some(t.id.as_str())
                    })
                };
                t.exited_code.is_some()
                    && (self
                        .plan_board_ui
                        .project_claims
                        .has_claims_for_terminal(&t.id)
                        || self
                            .plan_board_ui
                            .workers
                            .keys()
                            .any(|w| w.starts_with(&worker_prefix))
                        || has_task_in(&self.plan_board_ui.tasks)
                        || self
                            .plan_board_ui
                            .project_tasks
                            .values()
                            .any(|(_, tasks)| has_task_in(tasks)))
            })
            .map(|t| t.id.clone())
            .collect();
        for tid in exited_claim_owners {
            let worker_prefix = format!("{tid}:");
            self.plan_board_ui
                .workers
                .retain(|wid, _| !wid.starts_with(&worker_prefix));
            let affected = self
                .plan_board_ui
                .project_claims
                .release_all_for_terminal(&tid);
            for pk in affected {
                self.persist_project_claims(&pk);
            }
            let reset_tasks = |tasks: &mut [PlanTask]| {
                for task in tasks {
                    if task.state == PlanTaskState::Active
                        && (task.owner_terminal_id.as_deref() == Some(tid.as_str())
                            || task
                                .worker_id
                                .as_deref()
                                .is_some_and(|w| w.starts_with(&worker_prefix)))
                    {
                        task.state = PlanTaskState::Pending;
                        task.worker_id = None;
                        task.owner_terminal_id = None;
                        task.owner_session_id = None;
                        task.claimed = None;
                        task.blocked_reason = None;
                    }
                    if task.reviewer_terminal_id.as_deref() == Some(tid.as_str()) {
                        task.reviewer_terminal_id = None;
                    }
                }
            };
            reset_tasks(&mut self.plan_board_ui.tasks);
            for (_, tasks) in self.plan_board_ui.project_tasks.values_mut() {
                reset_tasks(tasks);
            }
            changed = true;
            attention_changed = true;
        }

        if let Some(rx) = &self.plan_board_ui.bg_approvals_rx {
            match rx.try_recv() {
                Ok(next) => {
                    self.plan_board_ui.bg_approvals_rx = None;
                    if next != self.plan_board_ui.pending_approvals {
                        self.plan_board_ui.pending_approvals = next;
                        changed = true;
                        attention_changed = true;
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.plan_board_ui.bg_approvals_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let has_active_subagent_source = self.plan_board_ui.subagent_host.active_count() > 0
            || !self.plan_board_ui.pending_approvals.is_empty()
            || self.terminals.tabs.iter().any(|t| {
                self.terminals
                    .activity
                    .activity_for(&t.id)
                    .is_some_and(|a| a.run_active)
            });
        let poll_approvals = self.plan_board_ui.bg_approvals_rx.is_none()
            && match self.plan_board_ui.last_approval_poll {
                None => true,
                Some(t) => has_active_subagent_source && t.elapsed() >= Duration::from_millis(250),
            };
        if poll_approvals {
            self.plan_board_ui.last_approval_poll = Some(Instant::now());
            if let Some(dir) = self.terminals.events_dir().cloned() {
                if let Some(wake) = self.bg_wake.clone() {
                    let (tx, rx) = mpsc::channel();
                    let prev = self.plan_board_ui.pending_approvals.clone();
                    self.plan_board_ui.bg_approvals_rx = Some(rx);
                    std::thread::spawn(move || {
                        let next = list_pending_approvals(&dir, None);
                        let changed = next != prev;
                        let _ = tx.send(next);
                        if changed {
                            wake();
                        }
                    });
                } else {
                    let next = list_pending_approvals(&dir, None);
                    if next != self.plan_board_ui.pending_approvals {
                        self.plan_board_ui.pending_approvals = next;
                        changed = true;
                        attention_changed = true;
                    }
                }
            }
        }

        let poll_sched = self
            .plan_board_ui
            .last_schedule_poll
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(SCHEDULE_TICK_MS));
        if poll_sched && self.plan_board_ui.scheduler.scheduled_count() > 0 {
            self.plan_board_ui.last_schedule_poll = Some(Instant::now());
            let now = now_ms();
            let (hour, minute, day) = selt_runtime::scheduler::local_hm_and_day(now);
            if self.poll_scheduled_plan_tasks_at(now, hour, minute, day) > 0 {
                changed = true;
            }
        }
        if self.poll_scheduled_tasks() {
            changed = true;
            attention_changed = true;
        }
        if attention_changed {
            self.sync_attention_and_notifications();
        }

        if self.poll_worldlines_background() {
            changed = true;
        }
        if self.palette.poll_bg_search() {
            changed = true;
        }
        if self.poll_companion_server() {
            changed = true;
        }
        changed |= self.drain_bg_session_send_outcomes();

        while let Ok(check) = self.plan_board_ui.bg_session_close_rx.try_recv() {
            self.complete_bg_session_close_check(check);
            changed = true;
        }

        self.poll_pending_async_subagent_wakeups();

        let now = Instant::now();
        let expired_grace: Vec<String> = self
            .plan_board_ui
            .collab_grace_until
            .iter()
            .filter(|(_, until)| now >= **until)
            .map(|(pk, _)| pk.clone())
            .collect();
        for pk in expired_grace {
            self.plan_board_ui.collab_grace_until.remove(&pk);
            if self.maybe_cleanup_finished_project_collaboration(&pk) {
                changed = true;
            }
        }

        changed
    }

    pub(crate) fn drain_bg_session_send_outcomes(&mut self) -> bool {
        let mut changed = false;
        while let Ok(outcome) = self.plan_board_ui.bg_session_send_rx.try_recv() {
            if outcome.ok {
                if let Some(key) = outcome.dedupe_key {
                    let now = Instant::now();
                    self.plan_board_ui
                        .recent_session_sends
                        .retain(|(_, _, _, ts)| {
                            now.saturating_duration_since(*ts) < SESSION_SEND_DEDUPE_TTL
                        });
                    while self.plan_board_ui.recent_session_sends.len() >= MAX_RECENT_SESSION_SENDS
                    {
                        self.plan_board_ui.recent_session_sends.pop_front();
                    }
                    self.plan_board_ui
                        .recent_session_sends
                        .push_back((key.0, key.1, key.2, now));
                }
                if let Some(ex) = outcome.peer_exchange {
                    self.record_peer_exchange(ex);
                }
                if let Some(rw) = outcome.reopen_working {
                    self.mark_board_session_working_on_task(
                        &rw.project_key,
                        &rw.terminal_id,
                        rw.session_id.as_deref(),
                        &rw.title,
                        &rw.task,
                    );
                }
                if let Some(rec) = outcome.external_hop_record {
                    let source_alive = self.terminals.tabs.iter().any(|t| t.id == rec.source_tid);
                    let peer_alive = rec
                        .peer_edit_seq
                        .as_ref()
                        .is_none_or(|(p, _)| self.terminals.tabs.iter().any(|t| t.id == *p));
                    let source_seq_unchanged = self
                        .plan_board_ui
                        .terminal_edit_seq
                        .get(&rec.source_tid)
                        .copied()
                        .unwrap_or(0)
                        == rec.source_edit_seq;
                    let peer_seq_unchanged = rec.peer_edit_seq.as_ref().is_none_or(|(p, seq)| {
                        self.plan_board_ui
                            .terminal_edit_seq
                            .get(p)
                            .copied()
                            .unwrap_or(0)
                            == *seq
                    });
                    if source_alive && peer_alive && source_seq_unchanged && peer_seq_unchanged {
                        self.record_external_target_hop(&rec.source_tid, &rec.target_key, rec.hop);
                    }
                }
                for (a, b) in outcome.reset_reviewer_hops_pairs {
                    if self.terminals.tabs.iter().any(|t| t.id == a)
                        && self.terminals.tabs.iter().any(|t| t.id == b)
                    {
                        self.reset_external_peer_pair_hops(&a, &b);
                    }
                }
                for (editor, observer, seq) in outcome.ack_peer_edit_pairs {
                    if self.terminals.tabs.iter().any(|t| t.id == editor)
                        && self.terminals.tabs.iter().any(|t| t.id == observer)
                    {
                        self.ack_peer_edit_progress_seq(&editor, &observer, seq);
                    }
                }
                if let Some((tid, offset)) = outcome.record_review_sidecar_offset
                    && self.terminals.tabs.iter().any(|t| t.id == tid)
                {
                    self.plan_board_ui
                        .terminal_last_review_sidecar_offset
                        .entry(tid)
                        .and_modify(|prev| *prev = (*prev).max(offset))
                        .or_insert(offset);
                }
                if let Some(tid) = outcome.reset_round_evidence_tid
                    && self.terminals.tabs.iter().any(|t| t.id == tid)
                {
                    self.reset_terminal_round_evidence(&tid);
                }
                if let Some((tid, offset)) = outcome.advance_round_sidecar_offset
                    && self.terminals.tabs.iter().any(|t| t.id == tid)
                {
                    self.plan_board_ui
                        .terminal_round_sidecar_offset
                        .entry(tid)
                        .and_modify(|prev| *prev = (*prev).max(offset))
                        .or_insert(offset);
                }
                if let Some(updates) = outcome.append_wait_buffer {
                    for upd in updates {
                        let still_waiting_on_task = self
                            .plan_board_ui
                            .board_sessions
                            .iter()
                            .find(|s| s.terminal_id == upd.waiter_tid)
                            .is_some_and(|s| {
                                s.waiting_on_tasks
                                    .iter()
                                    .any(|id| id.eq_ignore_ascii_case(&upd.entry.task_id))
                            });
                        if !still_waiting_on_task
                            && let Some(reg) = self
                                .plan_board_ui
                                .plan_wait_registrations
                                .get_mut(&upd.waiter_tid)
                            && reg.wait_gen == upd.wait_gen
                        {
                            reg.record_outcome(
                                &upd.entry.task_id,
                                upd.entry.source_tid.as_deref(),
                                upd.entry.line,
                                &upd.entry.touched_files,
                            );
                        }
                    }
                }
            } else {
                self.rollback_settle_waiter_for_terminal(
                    &outcome.target_tid,
                    outcome.disarm_parent_tid.as_deref(),
                    outcome.rollback_waiter_tid.as_deref(),
                );
            }
            changed = true;
        }
        while let Ok(req) = self.plan_board_ui.bg_reviewer_spawn_rx.try_recv() {
            self.finish_cross_model_reviewer_spawn(req);
            changed = true;
        }
        changed
    }

    pub(crate) fn poll_scheduled_plan_tasks_at(
        &mut self,
        now_ms: u64,
        hour: u8,
        minute: u8,
        day_key: u32,
    ) -> usize {
        let due = self
            .plan_board_ui
            .scheduler
            .poll_due(now_ms, hour, minute, day_key);
        let mut fired = 0usize;
        for item in due {
            if let Some(idx) = self
                .plan_board_ui
                .tasks
                .iter()
                .position(|t| t.text == item.task_text && t.state == PlanTaskState::Pending)
            {
                self.dispatch_plan_task(idx);
                fired += 1;
            }
        }
        fired
    }

    pub(crate) fn decide_subagent_approval_by_id(
        &mut self,
        request_id: &str,
        approved: bool,
    ) -> bool {
        let Some(idx) = self
            .plan_board_ui
            .pending_approvals
            .iter()
            .position(|r| r.request_id == request_id)
        else {
            return false;
        };
        let req = self.plan_board_ui.pending_approvals.remove(idx);
        if self.plan_board_ui.selected_approval_request_id.as_deref() == Some(request_id) {
            self.plan_board_ui.selected_approval_request_id = None;
        }
        if let Some(dir) = self.terminals.events_dir().cloned()
            && let Err(err) = write_approval_response(
                &dir,
                &req.parent_terminal_id,
                &req.run_id,
                &req.request_id,
                approved,
            )
        {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Approval relay failed: {err}"),
            );
        }
        self.sync_attention_and_notifications();
        true
    }

    pub(crate) fn finalize_plan_after_verify(&mut self, terminal_id: &str) {
        self.resolve_cli_verify_waiters(terminal_id);
        if self.worldlines.is_candidate_terminal(terminal_id) {
            return;
        }
        let info = self.verify.info_for(terminal_id);
        if info.state != VerifyState::Pass {
            return;
        }
        let tab_proj = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .map(|t| t.project_key.clone())
            .unwrap_or_else(|| self.active_project_key());
        // One-ticket-one-run invariant: a single verify run id may only close one ticket.
        if let Some(run_id) = info.run_id.as_deref()
            && let Some(ticket) = self.tasks_for_project(&tab_proj).iter().find_map(|t| {
                (t.state == PlanTaskState::Active)
                    .then(|| t.source.as_ref().map(|s| s.ref_id.clone()))
                    .flatten()
            })
            && let Err(err) = self.verify.citations.cite(run_id, &ticket)
        {
            self.push_toast(
                ToastTone::Warning,
                format!("Verify citation rejected for {ticket}: {err}"),
            );
            return;
        }
        let outcomes = self
            .plan_board_ui
            .terminal_tool_outcomes
            .get(terminal_id)
            .cloned()
            .unwrap_or_default();
        if finalize_plan_tasks(self.tasks_for_project_mut(&tab_proj), &outcomes, true, None) {
            if tab_proj == self.active_project_key() {
                self.sync_plan_scheduler();
            }
            self.persist_plan_file_for_project(&tab_proj, &[]);
            self.push_toast(
                ToastTone::Info,
                "Verified plan tasks marked Done".to_string(),
            );
        }
    }

    pub(crate) fn settle_dispatched_worker(
        &mut self,
        worker_id: &str,
        ended_cleanly: bool,
        interrupted: bool,
    ) {
        let Some(worker) = self.plan_board_ui.workers.remove(worker_id) else {
            return;
        };
        let mut release_owner_tid: Option<String> = None;
        if let Some(task) = self
            .tasks_for_project_mut(&worker.project_key)
            .iter_mut()
            .find(|t| t.worker_id.as_deref() == Some(worker_id))
        {
            release_owner_tid = task.owner_terminal_id.clone();
            let _ = settle_dispatch_task(
                task,
                worker_id,
                &worker.tool_outcomes,
                ended_cleanly,
                interrupted,
            );
        }
        if !worker.paths.is_empty()
            && let Some(owner_tid) = release_owner_tid.or(worker.owner_terminal_id)
        {
            let _ = self.release_project_claims_for_terminal(
                &worker.project_key,
                &owner_tid,
                Some(&worker.paths),
            );
        }
    }

    pub(crate) fn dispatch_plan_task_by_index(&mut self, idx: usize) {
        if idx >= self.plan_board_ui.tasks.len() {
            return;
        }
        let active_proj = self.active_project_key();
        let in_flight: Vec<String> = self
            .plan_board_ui
            .workers
            .values()
            .filter(|w| w.project_key == active_proj)
            .flat_map(|w| w.paths.iter().cloned())
            .collect();
        let chosen =
            match pick_dispatch_tasks_indexed(&self.plan_board_ui.tasks, &in_flight, Some(idx)) {
                Ok(list) => list,
                Err(err) => {
                    self.push_toast(crate::notifications::ToastTone::Warning, err);
                    return;
                }
            };
        self.dispatch_chosen_plan_tasks(chosen);
    }

    pub(crate) fn dispatch_plan_batch(&mut self) {
        let active_proj = self.active_project_key();
        let in_flight: Vec<String> = self
            .plan_board_ui
            .workers
            .values()
            .filter(|w| w.project_key == active_proj)
            .flat_map(|w| w.paths.iter().cloned())
            .collect();
        let chosen = match pick_dispatch_tasks_indexed(&self.plan_board_ui.tasks, &in_flight, None)
        {
            Ok(list) => list,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Warning, err);
                return;
            }
        };
        self.dispatch_chosen_plan_tasks(chosen);
    }

    fn dispatch_chosen_plan_tasks(&mut self, chosen: Vec<(usize, PlanTask)>) {
        if chosen.is_empty() {
            return;
        }
        let Some((parent_tid, parent_sid)) = self
            .terminals
            .active_tab()
            .filter(|t| t.exited_code.is_none())
            .map(|t| {
                let sid = match &t.kind {
                    selt_terminal::state::TerminalTabKind::Agent { session_id, .. }
                    | selt_terminal::state::TerminalTabKind::ExternalCli { session_id, .. } => {
                        session_id.clone()
                    }
                    selt_terminal::state::TerminalTabKind::Shell { .. } => None,
                };
                (t.id.clone(), sid)
            })
        else {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Open an active terminal before dispatching tasks",
            );
            return;
        };
        if self.worldlines.is_candidate_terminal(&parent_tid) {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Switch out of a Worldline candidate tab before dispatching Plan Board tasks",
            );
            return;
        }

        let active_proj = self.active_project_key();
        let target = self.plan_board_ui.dispatch_target.clone();
        let tasks_to_paste = if self.bg_wake.is_some() {
            match self.dispatch_plan_tasks_to_target(
                &active_proj,
                &parent_tid,
                parent_sid.as_deref(),
                chosen,
                &target,
                None,
                None,
                false,
                true,
            ) {
                Ok(outcome) => {
                    if outcome.fallback.is_empty() {
                        return;
                    }
                    outcome.fallback
                }
                Err(err) => {
                    self.push_toast(ToastTone::Warning, err);
                    return;
                }
            }
        } else {
            chosen
        };

        let mut jobs: Vec<(String, usize, PlanTask)> = Vec::new();
        for (slot_idx, task) in tasks_to_paste {
            self.plan_board_ui.next_worker_seq += 1;
            let wid = format!("{parent_tid}:w{}", self.plan_board_ui.next_worker_seq);
            jobs.push((wid, slot_idx, task));
        }

        let mut briefing_jobs: Vec<(String, PlanTask)> = jobs
            .iter()
            .map(|(wid, _, t)| (wid.clone(), t.clone()))
            .collect();
        for (i, t) in self.plan_board_ui.tasks.iter().enumerate() {
            if t.state != PlanTaskState::Done && !jobs.iter().any(|(_, ci, _)| *ci == i) {
                briefing_jobs.push((format!("plan:{i}"), t.clone()));
            }
        }

        let mut briefings = Vec::new();
        for (wid, slot_idx, task) in &jobs {
            let model =
                dispatch_worker_model(task, None).or_else(|| self.prefs.subagent_model.clone());
            let mut brief = format_dispatch_briefing(wid, task, &briefing_jobs);
            if let Some(m) = &model {
                brief.push_str(&format!("\n\nPreferred model: `{m}`"));
            }
            let slot_opt = if self.plan_board_ui.tasks.get(*slot_idx).is_some_and(|t| {
                plan_task_matches_dispatched(t, task) && t.state == PlanTaskState::Pending
            }) {
                self.plan_board_ui.tasks.get_mut(*slot_idx)
            } else {
                self.plan_board_ui.tasks.iter_mut().find(|t| {
                    plan_task_matches_dispatched(t, task) && t.state == PlanTaskState::Pending
                })
            };
            if let Some(slot) = slot_opt {
                slot.state = PlanTaskState::Active;
                slot.worker_id = Some(wid.clone());
                slot.claimed = (!task.paths.is_empty()).then(|| task.paths.clone());
            }
            self.plan_board_ui.workers.insert(
                wid.clone(),
                DispatchedWorker {
                    project_key: active_proj.clone(),
                    owner_terminal_id: None,
                    paths: task.paths.clone(),
                    tool_outcomes: BTreeMap::new(),
                },
            );
            briefings.push(brief);
        }

        let combined = briefings.join("\n\n---\n\n");
        self.terminals.send_paste(&combined);
        self.last_preview_draft = Some(combined);
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_plan_tasks_to_target(
        &mut self,
        project_key: &str,
        parent_tid: &str,
        parent_sid: Option<&str>,
        chosen: Vec<(usize, PlanTask)>,
        target: &str,
        model_override_arg: Option<&str>,
        effort_override_arg: Option<&str>,
        focus: bool,
        allow_paste_fallback: bool,
    ) -> Result<DispatchPlanOutcome, String> {
        let norm_target = target.trim().to_ascii_lowercase();
        let external_cli = if matches!(norm_target.as_str(), "" | "agent" | "selt" | "core") {
            None
        } else if let Some(cli) = ExternalCli::from_id(&norm_target) {
            Some(cli)
        } else {
            return Err(format!("Unsupported dispatch target '{target}'"));
        };
        let cwd = self
            .project_root_for_key(project_key)
            .unwrap_or_else(|| self.default_terminal_cwd());

        let mut preview_jobs: Vec<(String, PlanTask)> = chosen
            .iter()
            .enumerate()
            .map(|(i, (_, t))| (format!("preview:{i}"), t.clone()))
            .collect();
        for (i, t) in self.tasks_for_project(project_key).iter().enumerate() {
            if t.state != PlanTaskState::Done && !chosen.iter().any(|(ci, _)| *ci == i) {
                preview_jobs.push((format!("plan:{i}"), t.clone()));
            }
        }
        let mut fallback = Vec::new();
        let mut spawned_children: Vec<DispatchedWorkerChild> = Vec::new();
        let mut last_brief: Option<String> = None;
        let mut first_claim_err: Option<String> = None;

        for (idx, (slot_idx, task)) in chosen.into_iter().enumerate() {
            if !task.paths.is_empty() {
                let claim_err = self
                    .validate_claim_paths_under_project(project_key, parent_tid, &task.paths)
                    .and_then(|()| {
                        self.plan_board_ui
                            .project_claims
                            .check_conflict_for_handoff(project_key, Some(parent_tid), &task.paths)
                    })
                    .err()
                    .map(|err| match err {
                        selt_runtime::project_claims::AcquireClaimError::Invalid(e) => e,
                        selt_runtime::project_claims::AcquireClaimError::Conflict(c) => format!(
                            "Claim conflict on '{}' held by '{}' ({})",
                            c.path, c.held_by_title, c.held_by_terminal_id
                        ),
                    });
                if let Some(msg) = claim_err {
                    if first_claim_err.is_none() {
                        first_claim_err = Some(msg);
                    }
                    continue;
                }
            }

            let preview_wid = format!("preview:{idx}");
            let explicit_model = model_override_arg
                .map(ToString::to_string)
                .or_else(|| dispatch_worker_model(&task, None));
            let mut brief = format_dispatch_briefing(&preview_wid, &task, &preview_jobs);
            if external_cli.is_none()
                && let Some(m) = explicit_model
                    .as_deref()
                    .or(self.prefs.subagent_model.as_deref())
            {
                brief.push_str(&format!("\n\nPreferred model: `{m}`"));
            }
            let collapsed_title: String = task
                .text
                .chars()
                .map(|c| if c.is_control() { ' ' } else { c })
                .collect::<String>()
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let short_title = if collapsed_title.chars().count() > 48 {
                let mut s: String = collapsed_title.chars().take(47).collect();
                s.push('…');
                s
            } else {
                collapsed_title
            };
            let title_opt = (!short_title.is_empty()).then(|| short_title.clone());

            let spawn_res: Result<(String, Option<String>, String), String> = match external_cli {
                None => {
                    let (provider_override, model_override) = explicit_model
                        .as_deref()
                        .map(crate::cli_bridge::split_provider_model)
                        .map(|(p, m)| (p, Some(m)))
                        .unwrap_or((None, None));
                    self.spawn_core_agent_handoff(crate::terminal_chooser::CoreAgentHandoffOpts {
                        cwd_override: Some(cwd.clone()),
                        project_key_override: Some(project_key.to_string()),
                        source_terminal_id: Some(parent_tid.to_string()),
                        source_session_id: parent_sid.map(ToString::to_string),
                        notify_parent: true,
                        provider_override,
                        model_override,
                        effort_override: effort_override_arg.map(ToString::to_string),
                        use_delegated_defaults: model_override_arg.is_none(),
                        initial_prompt: brief.clone(),
                        title_override: title_opt.clone(),
                        focus,
                    })
                    .map(|(tid, sid)| (tid, (!sid.is_empty()).then_some(sid), "agent".to_string()))
                }
                Some(cli) => {
                    let external_model = model_override_arg
                        .map(|raw| crate::cli_bridge::split_provider_model(raw).1);
                    crate::terminal_chooser::spawn_external_cli_handoff(
                        self,
                        crate::terminal_chooser::ExternalCliHandoff {
                            cwd: cwd.clone(),
                            project_key_override: Some(project_key.to_string()),
                            source_terminal_id: Some(parent_tid.to_string()),
                            source_session_id: parent_sid.map(ToString::to_string),
                            notify_parent: true,
                            cli,
                            prompt: &brief,
                            model: external_model.as_deref(),
                            effort: effort_override_arg,
                            title_override: title_opt.as_deref(),
                            focus,
                        },
                    )
                    .map(|tid| (tid, None, cli.id().to_string()))
                }
            };

            match spawn_res {
                Ok((child_tid, child_sid, spawned_target)) => {
                    self.plan_board_ui.next_worker_seq += 1;
                    let wid = format!("{child_tid}:w{}", self.plan_board_ui.next_worker_seq);
                    let resolved_title = title_opt.as_deref().unwrap_or(&task.text);
                    let claim_reason = format!("plan dispatch: {resolved_title}");
                    let claims_ok = self.register_spawned_child_claims_and_board_entry(
                        project_key,
                        Some(parent_tid),
                        &child_tid,
                        child_sid.as_deref(),
                        resolved_title,
                        Some(&task.text),
                        &task.paths,
                        &claim_reason,
                    );
                    let tasks_mut = self.tasks_for_project_mut(project_key);
                    let slot_opt = if tasks_mut.get(slot_idx).is_some_and(|t| {
                        plan_task_matches_dispatched(t, &task) && t.state == PlanTaskState::Pending
                    }) {
                        tasks_mut.get_mut(slot_idx)
                    } else {
                        tasks_mut.iter_mut().find(|t| {
                            plan_task_matches_dispatched(t, &task)
                                && t.state == PlanTaskState::Pending
                        })
                    };
                    if let Some(slot) = slot_opt {
                        slot.state = PlanTaskState::Active;
                        slot.worker_id = Some(wid.clone());
                        slot.owner_terminal_id = Some(child_tid.clone());
                        slot.owner_session_id = child_sid.clone();
                        slot.claimed =
                            (claims_ok && !task.paths.is_empty()).then(|| task.paths.clone());
                    }
                    self.plan_board_ui.workers.insert(
                        wid,
                        DispatchedWorker {
                            project_key: project_key.to_string(),
                            owner_terminal_id: Some(child_tid.clone()),
                            paths: if claims_ok {
                                task.paths.clone()
                            } else {
                                Vec::new()
                            },
                            tool_outcomes: BTreeMap::new(),
                        },
                    );
                    spawned_children.push(DispatchedWorkerChild {
                        terminal_id: child_tid,
                        session_id: child_sid,
                        title: short_title,
                        target: spawned_target,
                    });
                    last_brief = Some(brief);
                }
                Err(err) => {
                    if allow_paste_fallback {
                        fallback.push((slot_idx, task));
                    } else if spawned_children.is_empty() {
                        return Err(err);
                    }
                }
            }
        }
        if spawned_children.len() > 1
            && let Some(events_dir) = self.terminals.events_dir().cloned()
        {
            let mut lines = vec!["Dispatched sibling workers in this batch:".to_string()];
            for child in &spawned_children {
                let sid_part = child
                    .session_id
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|s| format!(", session=`{s}`"))
                    .unwrap_or_default();
                lines.push(format!(
                    "- **{}** (terminal=`{}`{sid_part})",
                    child.title, child.terminal_id
                ));
            }
            let body = lines.join("\n");
            let targets: Vec<String> = spawned_children[..spawned_children.len() - 1]
                .iter()
                .map(|c| c.terminal_id.clone())
                .collect();
            let msg = dispatch_roster_inbox_message(body);
            let writes = targets.into_iter().map(|tid| (tid, msg.clone())).collect();
            self.dispatch_inbox_writes(
                "selt-dispatch-roster",
                Some(project_key),
                events_dir,
                writes,
            );
        }
        if let Some(brief) = last_brief {
            self.last_preview_draft = Some(brief);
        }
        if spawned_children.is_empty()
            && fallback.is_empty()
            && let Some(err) = first_claim_err
        {
            return Err(err);
        }
        if allow_paste_fallback && let Some(err) = first_claim_err {
            self.push_toast(ToastTone::Warning, err);
        }
        Ok(DispatchPlanOutcome {
            spawned: spawned_children,
            fallback,
        })
    }

    pub(crate) fn handle_cli_plan_task_dispatch(&mut self, pending: PendingCliCommand) {
        let cmd = &pending.command;
        let (source_tid, source_sid, source_project, _) =
            match self.resolve_plan_task_caller(cmd, "plan_task_dispatch") {
                Ok(v) => v,
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            };
        if self.session_handoff_depth(&source_tid, &source_project) >= 1 {
            let _ = pending.reply_tx.send(CliControlResponse::err(
                "Delegated handoff sessions cannot dispatch nested workers; coordinate with your parent session instead.",
            ));
            return;
        }
        self.ensure_plan_tasks_loaded_for_project(&source_project);
        let crate::session_messaging::PlanTaskSelector {
            index: task_index,
            id: task_id,
            text: task_text,
        } = match Self::parse_plan_task_selector(cmd) {
            Ok(v) => v,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let single_idx = if task_index.is_some() || task_id.is_some() || task_text.is_some() {
            let tasks = self.tasks_for_project(&source_project);
            match resolve_plan_task_selector(tasks, task_index, task_id, task_text) {
                Ok(idx) => Some(idx),
                Err(err) => {
                    let _ = pending.reply_tx.send(CliControlResponse::err(err));
                    return;
                }
            }
        } else {
            None
        };
        let in_flight: Vec<String> = self
            .plan_board_ui
            .workers
            .values()
            .filter(|w| w.project_key == source_project)
            .flat_map(|w| w.paths.iter().cloned())
            .collect();
        let chosen = match pick_dispatch_tasks_indexed(
            self.tasks_for_project(&source_project),
            &in_flight,
            single_idx,
        ) {
            Ok(list) => list,
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
                return;
            }
        };
        let target = cmd
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| self.plan_board_ui.dispatch_target.clone());
        let model = cmd
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let effort = match cmd.get("effort") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let norm = raw.trim().to_ascii_lowercase();
                if norm.is_empty() {
                    None
                } else if matches!(norm.as_str(), "off" | "low" | "medium" | "high" | "max") {
                    Some(norm)
                } else {
                    let _ = pending.reply_tx.send(CliControlResponse::err(format!(
                        "Invalid effort '{raw}' (expected off, low, medium, high, or max)"
                    )));
                    return;
                }
            }
            Some(_) => {
                let _ = pending
                    .reply_tx
                    .send(CliControlResponse::err("effort must be a string"));
                return;
            }
        };
        let focus = cmd.get("focus").and_then(Value::as_bool).unwrap_or(false);
        let effective_focus = focus && source_project == self.active_project_key();

        match self.dispatch_plan_tasks_to_target(
            &source_project,
            &source_tid,
            source_sid.as_deref(),
            chosen,
            &target,
            model,
            effort.as_deref(),
            effective_focus,
            false,
        ) {
            Ok(outcome) => {
                if !outcome.spawned.is_empty() {
                    self.set_external_no_progress_hops(&source_tid, 0);
                }
                if effective_focus && !outcome.spawned.is_empty() {
                    self.pending_focus_terminal = true;
                }
                let workers: Vec<Value> = outcome
                    .spawned
                    .iter()
                    .map(|child| {
                        json!({
                            "terminalId": child.terminal_id,
                            "sessionId": child.session_id,
                            "title": child.title,
                            "target": child.target,
                        })
                    })
                    .collect();
                let _ = pending.reply_tx.send(CliControlResponse::ok_msg(
                    format!("Dispatched {} worker(s) ({})", workers.len(), target),
                    Some(json!({
                        "projectKey": source_project,
                        "target": target,
                        "focused": effective_focus,
                        "workers": workers,
                    })),
                ));
            }
            Err(err) => {
                let _ = pending.reply_tx.send(CliControlResponse::err(err));
            }
        }
    }

    fn strip_macos_private_alias(path: &std::path::Path) -> &std::path::Path {
        if let Ok(rest) = path.strip_prefix("/private") {
            let s = rest.to_string_lossy();
            if s.starts_with("var/")
                || s == "var"
                || s.starts_with("tmp/")
                || s == "tmp"
                || s.starts_with("etc/")
                || s == "etc"
            {
                return rest;
            }
        }
        path.strip_prefix("/").unwrap_or(path)
    }

    /// Pure lexical path normalization (zero blocking FS syscalls on the UI thread).
    /// Rejects out-of-repo absolute paths, empty paths, NUL bytes, and `..` traversal.
    pub(crate) fn normalize_plan_rel_path_for_root(
        raw: &str,
        root: Option<&std::path::Path>,
    ) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.contains('\0') {
            return None;
        }
        let normalized_raw = trimmed.replace('\\', "/");
        let p = PathBuf::from(&normalized_raw);
        let rel_path: PathBuf = if p.is_absolute() {
            let root = root.filter(|r| r.is_absolute())?;
            let normalized_root = PathBuf::from(root.to_string_lossy().replace('\\', "/"));
            if let Ok(rel) = p.strip_prefix(&normalized_root) {
                rel.to_path_buf()
            } else {
                let norm_p = Self::strip_macos_private_alias(&p);
                let norm_r = Self::strip_macos_private_alias(&normalized_root);
                norm_p.strip_prefix(norm_r).ok()?.to_path_buf()
            }
        } else {
            p
        };
        let mut parts: Vec<String> = Vec::new();
        for comp in rel_path.components() {
            match comp {
                std::path::Component::CurDir => {}
                std::path::Component::Normal(seg) => {
                    let s = seg.to_string_lossy();
                    if !s.is_empty() {
                        parts.push(s.into_owned());
                    }
                }
                std::path::Component::ParentDir
                | std::path::Component::RootDir
                | std::path::Component::Prefix(_) => return None,
            }
        }
        if parts.is_empty() {
            return None;
        }
        Some(parts.join("/"))
    }
}
