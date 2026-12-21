//! SubagentHost supervision, Plan Board worker dispatch, `/plan` extraction,
//! child-to-parent approval relay, Verify-gated finalization, and ScheduleRunner
//! polling (`v0.1.80:electron/{subagents,plan-board,scheduler}.ts`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use selt_shared::now_ms;

use selt_runtime::plan_board::{
    BoardSessionStatus, MAX_BOARD_SESSION_PATHS, MAX_DISPATCH_WORKERS, MAX_PLAN_TASKS, PlanTask,
    PlanTaskState, SCHEDULE_TICK_MS, dispatch_worker_model, finalize_plan_tasks,
    format_dispatch_briefing, merge_plan_with_external_tasks, parse_plan_tasks,
    pick_dispatch_tasks, settle_dispatch_task,
};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
use selt_runtime::verify::VerifyState;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::session_inbox::{
    SessionInboxKind, SessionInboxMessage, append_session_inbox_message,
};
use selt_shared::subagent_approval::{list_pending_approvals, write_approval_response};
use selt_shared::subagent_wire::SubagentOutcome;

const MAX_RECENT_SESSION_SENDS: usize = 32;
const SESSION_SEND_DEDUPE_TTL: Duration = Duration::from_secs(60);

use crate::app::{ActivePane, AppState};
use crate::notifications::ToastTone;

#[derive(Clone, Debug)]
pub(crate) struct DispatchedWorker {
    pub(crate) paths: Vec<String>,
    pub(crate) tool_outcomes: BTreeMap<String, bool>,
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
            }
            SidecarEventKind::Plan { text } => {
                let root = self.active_root();
                let parsed = parse_plan_tasks(text, root.as_deref());
                if !parsed.is_empty() {
                    let count = parsed.len();
                    let merged = merge_plan_with_external_tasks(
                        parsed,
                        &self.plan_board_ui.tasks,
                        MAX_PLAN_TASKS,
                    );
                    self.plan_board_ui.tasks = merged;
                    self.plan_board_ui.source_file = Some("/plan".to_string());
                    self.sync_plan_scheduler();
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
                if let Err(err) = self.plan_board_ui.subagent_host.handle_spawn(
                    &events_dir,
                    &ev.terminal_id,
                    run_id,
                    task_file,
                    &root,
                    is_worldline,
                    auto_approve,
                    extra_env,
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
                if matches!(
                    name.as_str(),
                    "edit" | "edit_file" | "write_file" | "delete_file" | "rename_file"
                ) {
                    if *ok {
                        self.plan_board_ui
                            .recent_session_sends
                            .retain(|(src, _, _, _)| src != &ev.terminal_id);
                    }
                    if let Some(raw_p) = path.as_deref() {
                        let (tab_proj, tab_root) = self
                            .terminals
                            .tabs
                            .iter()
                            .find(|t| t.id == ev.terminal_id)
                            .map(|t| {
                                let proj = t.project_key.clone();
                                let root = self
                                    .workspace
                                    .projects()
                                    .iter()
                                    .find(|p| p.storage_key == proj)
                                    .map(|p| p.root.clone())
                                    .or_else(|| {
                                        (!t.cwd.as_os_str().is_empty()).then(|| t.cwd.clone())
                                    });
                                (Some(proj), root)
                            })
                            .unwrap_or((None, None));
                        let rel =
                            Self::normalize_plan_rel_path_for_root(raw_p, tab_root.as_deref());
                        self.plan_board_ui
                            .terminal_tool_outcomes
                            .entry(ev.terminal_id.clone())
                            .or_default()
                            .insert(rel.clone(), *ok);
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
                            if tab_proj.as_deref() == Some(self.active_project_key().as_str()) {
                                self.mark_plan_progress_for_path(&rel);
                            }
                        }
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
        for (parent_tid, res) in settled {
            if let Some(proj_key) = self
                .terminals
                .tabs
                .iter()
                .find(|t| t.id == parent_tid)
                .map(|t| t.project_key.clone())
                && !self.worldlines.is_candidate_terminal(&parent_tid)
            {
                if !res.touched.is_empty()
                    && let Some(root) = self
                        .workspace
                        .projects()
                        .iter()
                        .find(|p| p.storage_key == proj_key)
                        .map(|p| p.root.clone())
                        .or_else(|| {
                            self.terminals
                                .tabs
                                .iter()
                                .find(|t| t.id == parent_tid && !t.cwd.as_os_str().is_empty())
                                .map(|t| t.cwd.clone())
                        })
                {
                    let mut targets = vec![parent_tid.clone()];
                    targets.extend(self.ancestor_timeline_parents(&parent_tid));
                    for target_tid in &targets {
                        for touched_path in &res.touched {
                            self.timeline.record_delegated_file_change(
                                target_tid,
                                &res.run_id,
                                &root,
                                "edit",
                                touched_path,
                                true,
                            );
                        }
                    }
                }
                self.sync_subagent_project_claims(&parent_tid, &proj_key);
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

        let exited_claim_owners: Vec<String> = self
            .terminals
            .tabs
            .iter()
            .filter(|t| {
                t.exited_code.is_some()
                    && (self
                        .plan_board_ui
                        .project_claims
                        .has_claims_for_terminal(&t.id)
                        || self.plan_board_ui.tasks.iter().any(|task| {
                            (task.state == PlanTaskState::Active
                                && task.owner_terminal_id.as_deref() == Some(t.id.as_str()))
                                || task.reviewer_terminal_id.as_deref() == Some(t.id.as_str())
                        }))
            })
            .map(|t| t.id.clone())
            .collect();
        for tid in exited_claim_owners {
            let affected = self
                .plan_board_ui
                .project_claims
                .release_all_for_terminal(&tid);
            for pk in affected {
                self.persist_project_claims(&pk);
            }
            for task in &mut self.plan_board_ui.tasks {
                if task.state == PlanTaskState::Active
                    && task.owner_terminal_id.as_deref() == Some(tid.as_str())
                {
                    task.state = PlanTaskState::Pending;
                    task.owner_terminal_id = None;
                    task.owner_session_id = None;
                    task.blocked_reason = None;
                }
                if task.reviewer_terminal_id.as_deref() == Some(tid.as_str()) {
                    task.reviewer_terminal_id = None;
                }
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
            } else if let Some(target) = self
                .terminals
                .tabs
                .iter_mut()
                .find(|t| t.id == outcome.target_tid)
            {
                if let Some(tid) = outcome.disarm_parent_tid
                    && let Some(ref mut hp) = target.handoff_parent
                    && hp.terminal_id == tid
                {
                    hp.notify_on_settle = false;
                }
                if let Some(rtid) = outcome.rollback_waiter_tid {
                    target.settle_waiters.retain(|w| w.terminal_id != rtid);
                }
            }
            changed = true;
        }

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
        let info = self.verify.info_for(terminal_id);
        if info.state != VerifyState::Pass {
            return;
        }
        // One-ticket-one-run invariant: a single verify run id may only close one ticket.
        if let Some(run_id) = info.run_id.as_deref()
            && let Some(ticket) = self.plan_board_ui.tasks.iter().find_map(|t| {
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
        if finalize_plan_tasks(&mut self.plan_board_ui.tasks, &outcomes, true, None) {
            self.sync_plan_scheduler();
            self.persist_plan_file();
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
        if let Some(task) = self
            .plan_board_ui
            .tasks
            .iter_mut()
            .find(|t| t.worker_id.as_deref() == Some(worker_id))
        {
            let _ = settle_dispatch_task(
                task,
                worker_id,
                &worker.tool_outcomes,
                ended_cleanly,
                interrupted,
            );
        }
    }

    pub(crate) fn dispatch_plan_task_by_index(&mut self, idx: usize) {
        let Some(task_text) = self.plan_board_ui.tasks.get(idx).map(|t| t.text.clone()) else {
            return;
        };
        let remaining = MAX_DISPATCH_WORKERS.saturating_sub(self.plan_board_ui.workers.len());
        let in_flight: Vec<String> = self
            .plan_board_ui
            .workers
            .values()
            .flat_map(|w| w.paths.iter().cloned())
            .collect();
        let chosen = match pick_dispatch_tasks(
            &self.plan_board_ui.tasks,
            remaining,
            &in_flight,
            Some(&task_text),
        ) {
            Ok(list) => list,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Warning, err);
                return;
            }
        };
        self.dispatch_chosen_plan_tasks(chosen);
    }

    pub(crate) fn dispatch_plan_batch(&mut self) {
        let remaining = MAX_DISPATCH_WORKERS.saturating_sub(self.plan_board_ui.workers.len());
        let in_flight: Vec<String> = self
            .plan_board_ui
            .workers
            .values()
            .flat_map(|w| w.paths.iter().cloned())
            .collect();
        let chosen =
            match pick_dispatch_tasks(&self.plan_board_ui.tasks, remaining, &in_flight, None) {
                Ok(list) => list,
                Err(err) => {
                    self.push_toast(crate::notifications::ToastTone::Warning, err);
                    return;
                }
            };
        self.dispatch_chosen_plan_tasks(chosen);
    }

    fn dispatch_chosen_plan_tasks(&mut self, chosen: Vec<PlanTask>) {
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

        let tasks_to_paste = if self.bg_wake.is_some() {
            let active_proj = self.active_project_key();
            let mut preview_jobs: Vec<(String, PlanTask)> = chosen
                .iter()
                .enumerate()
                .map(|(i, t)| (format!("preview:{i}"), t.clone()))
                .collect();
            for (i, t) in self.plan_board_ui.tasks.iter().enumerate() {
                if t.state != PlanTaskState::Done && !chosen.iter().any(|c| c.text == t.text) {
                    preview_jobs.push((format!("plan:{i}"), t.clone()));
                }
            }
            let mut fallback = Vec::new();
            let mut spawned_children: Vec<(String, Option<String>, String)> = Vec::new();
            let mut last_brief: Option<String> = None;

            for (idx, task) in chosen.into_iter().enumerate() {
                let preview_wid = format!("preview:{idx}");
                let explicit_model = dispatch_worker_model(&task, None);
                // `spawn_core_agent_handoff` appends active peers & shared Plan Board notes once.
                let mut brief = format_dispatch_briefing(&preview_wid, &task, &preview_jobs);
                if let Some(m) = explicit_model
                    .as_deref()
                    .or(self.prefs.subagent_model.as_deref())
                {
                    brief.push_str(&format!("\n\nPreferred model: `{m}`"));
                }
                let (provider_override, model_override) = explicit_model
                    .as_deref()
                    .and_then(|raw| raw.split_once('/'))
                    .map(|(p, m)| (Some(p.trim().to_string()), Some(m.trim().to_string())))
                    .unwrap_or((None, None));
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
                match self.spawn_core_agent_handoff(crate::terminal_chooser::CoreAgentHandoffOpts {
                    cwd_override: self.active_root(),
                    project_key_override: Some(active_proj.clone()),
                    source_terminal_id: Some(parent_tid.clone()),
                    source_session_id: parent_sid.clone(),
                    notify_parent: true,
                    provider_override,
                    model_override,
                    effort_override: None,
                    use_delegated_defaults: true,
                    initial_prompt: brief.clone(),
                    title_override: (!short_title.is_empty()).then(|| short_title.clone()),
                    focus: false,
                }) {
                    Ok((child_tid, child_sid)) => {
                        self.plan_board_ui.next_worker_seq += 1;
                        let wid = format!("{child_tid}:w{}", self.plan_board_ui.next_worker_seq);
                        if let Some(slot) = self
                            .plan_board_ui
                            .tasks
                            .iter_mut()
                            .find(|t| t.text == task.text && t.state == PlanTaskState::Pending)
                        {
                            slot.state = PlanTaskState::Active;
                            slot.worker_id = Some(wid.clone());
                            slot.claimed = (!task.paths.is_empty()).then(|| task.paths.clone());
                        }
                        self.plan_board_ui.workers.insert(
                            wid,
                            DispatchedWorker {
                                paths: task.paths.clone(),
                                tool_outcomes: BTreeMap::new(),
                            },
                        );
                        if let Some(entry) = self
                            .plan_board_ui
                            .board_sessions
                            .iter_mut()
                            .find(|s| s.terminal_id == child_tid)
                        {
                            entry.task_text = Some(task.text.clone());
                            entry.paths = task.paths.clone();
                        }
                        spawned_children.push((
                            child_tid,
                            (!child_sid.is_empty()).then_some(child_sid),
                            short_title,
                        ));
                        last_brief = Some(brief);
                    }
                    Err(_) => {
                        fallback.push(task);
                    }
                }
            }
            if spawned_children.len() > 1
                && let Some(events_dir) = self.terminals.events_dir().cloned()
            {
                let mut lines = vec!["Dispatched sibling workers in this batch:".to_string()];
                for (tid, sid, title) in &spawned_children {
                    let sid_part = sid
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(|s| format!(", session=`{s}`"))
                        .unwrap_or_default();
                    lines.push(format!("- **{title}** (terminal=`{tid}`{sid_part})"));
                }
                let body = lines.join("\n");
                let targets: Vec<String> = spawned_children[..spawned_children.len() - 1]
                    .iter()
                    .map(|(tid, _, _)| tid.clone())
                    .collect();
                let deliver = move || {
                    let mut msg = SessionInboxMessage::new(SessionInboxKind::BoardNote, body);
                    msg.topic = Some("dispatch-roster".to_string());
                    msg.hop = 0;
                    msg.from_terminal_id = None;
                    for tid in targets {
                        let _ = append_session_inbox_message(&events_dir, &tid, &msg);
                    }
                };
                if self.bg_wake.is_some() {
                    let _ = std::thread::Builder::new()
                        .name("selt-dispatch-roster".into())
                        .spawn(deliver);
                } else {
                    deliver();
                }
            }
            if let Some(brief) = last_brief {
                self.last_preview_draft = Some(brief);
            }
            if fallback.is_empty() {
                return;
            }
            fallback
        } else {
            chosen
        };

        let mut jobs: Vec<(String, PlanTask)> = Vec::new();
        for task in tasks_to_paste {
            self.plan_board_ui.next_worker_seq += 1;
            let wid = format!("{parent_tid}:w{}", self.plan_board_ui.next_worker_seq);
            jobs.push((wid, task));
        }

        let mut briefing_jobs = jobs.clone();
        for (i, t) in self.plan_board_ui.tasks.iter().enumerate() {
            if t.state != PlanTaskState::Done && !jobs.iter().any(|(_, j)| j.text == t.text) {
                briefing_jobs.push((format!("plan:{i}"), t.clone()));
            }
        }

        let mut briefings = Vec::new();
        for (wid, task) in &jobs {
            let model =
                dispatch_worker_model(task, None).or_else(|| self.prefs.subagent_model.clone());
            let mut brief = format_dispatch_briefing(wid, task, &briefing_jobs);
            if let Some(m) = &model {
                brief.push_str(&format!("\n\nPreferred model: `{m}`"));
            }
            if let Some(slot) = self
                .plan_board_ui
                .tasks
                .iter_mut()
                .find(|t| t.text == task.text && t.state == PlanTaskState::Pending)
            {
                slot.state = PlanTaskState::Active;
                slot.worker_id = Some(wid.clone());
                slot.claimed = (!task.paths.is_empty()).then(|| task.paths.clone());
            }
            self.plan_board_ui.workers.insert(
                wid.clone(),
                DispatchedWorker {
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

    fn normalize_plan_rel_path_for_root(raw: &str, root: Option<&std::path::Path>) -> String {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute()
            && let Some(root) = root
        {
            if let Ok(rel) = p.strip_prefix(root) {
                return rel.to_string_lossy().replace('\\', "/");
            }
            if let Ok(canon_root) = std::fs::canonicalize(root)
                && let Ok(rel) = p.strip_prefix(&canon_root)
            {
                return rel.to_string_lossy().replace('\\', "/");
            }
        }
        raw.trim().replace('\\', "/")
    }
}
