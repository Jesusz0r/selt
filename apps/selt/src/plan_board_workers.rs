//! SubagentHost supervision, Plan Board worker dispatch, `/plan` extraction,
//! child-to-parent approval relay, Verify-gated finalization, and ScheduleRunner
//! polling (`v0.1.80:electron/{subagents,plan-board,scheduler}.ts`).

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use selt_runtime::plan_board::{
    MAX_DISPATCH_WORKERS, MAX_PLAN_TASKS, PlanTask, PlanTaskState, SCHEDULE_TICK_MS,
    dispatch_worker_model, finalize_plan_tasks, format_dispatch_briefing,
    merge_plan_with_external_tasks, parse_plan_tasks, pick_dispatch_tasks, settle_dispatch_task,
};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
use selt_runtime::verify::VerifyState;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::subagent_approval::{list_pending_approvals, write_approval_response};
use selt_shared::subagent_wire::SubagentOutcome;

use crate::app::{ActivePane, AppState};
use crate::notifications::ToastTone;

#[derive(Clone, Debug)]
pub(crate) struct DispatchedWorker {
    pub(crate) task_text: String,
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

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl AppState {
    pub(crate) fn sync_plan_scheduler(&mut self) {
        self.plan_board_ui
            .scheduler
            .sync_tasks(&self.plan_board_ui.tasks, now_ms());
    }

    pub(crate) fn toggle_plan_scheduler(&mut self) {
        self.plan_board_ui.scheduler.enabled = !self.plan_board_ui.scheduler.enabled;
        let label = if self.plan_board_ui.scheduler.enabled {
            "enabled"
        } else {
            "paused"
        };
        self.status_message = Some(format!("Plan schedules {label}"));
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
                }
            }
            SidecarEventKind::SubagentCancel { run_id } => {
                self.plan_board_ui.subagent_host.kill_run(
                    &ev.terminal_id,
                    run_id,
                    "cancelled by parent",
                );
            }
            SidecarEventKind::ToolEnd { name, ok, path } => {
                if matches!(
                    name.as_str(),
                    "edit" | "edit_file" | "write_file" | "delete_file" | "rename_file"
                ) && let Some(raw_p) = path.as_deref()
                {
                    let rel = self.normalize_plan_rel_path(raw_p);
                    self.plan_board_ui
                        .terminal_tool_outcomes
                        .entry(ev.terminal_id.clone())
                        .or_default()
                        .insert(rel.clone(), *ok);
                    for worker in self.plan_board_ui.workers.values_mut() {
                        if worker
                            .paths
                            .iter()
                            .any(|p| rel == *p || rel.ends_with(&format!("/{p}")))
                        {
                            worker.tool_outcomes.insert(rel.clone(), *ok);
                        }
                    }
                    if *ok {
                        self.mark_plan_progress_for_path(&rel);
                    }
                }
            }
            SidecarEventKind::AgentSettled { outcome, .. } => {
                self.release_agent_lease(&ev.terminal_id);
                let clean = outcome.as_deref().unwrap_or("success") == "success";
                let interrupted = outcome.as_deref() == Some("interrupted");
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
            }
            SidecarEventKind::AgentSettings {
                model,
                thinking_level,
                ..
            } => {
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
        }

        let settled = self
            .plan_board_ui
            .subagent_host
            .drain_settled_notifications();
        for (_parent_tid, res) in settled {
            let tone = match res.outcome {
                SubagentOutcome::Settled => ToastTone::Info,
                SubagentOutcome::Failed | SubagentOutcome::Killed => ToastTone::Warning,
            };
            self.push_toast(
                tone,
                format!("Subagent {} {}", res.run_id, res.outcome.as_str()),
            );
            changed = true;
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
        let poll_approvals = self.plan_board_ui.bg_approvals_rx.is_none()
            && self
                .plan_board_ui
                .last_approval_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
        if poll_approvals {
            self.plan_board_ui.last_approval_poll = Some(Instant::now());
            if let Some(dir) = self.terminals.events_dir().cloned() {
                if let Some(wake) = self.bg_wake.clone() {
                    let (tx, rx) = mpsc::channel();
                    self.plan_board_ui.bg_approvals_rx = Some(rx);
                    std::thread::spawn(move || {
                        let next = list_pending_approvals(&dir, None);
                        let _ = tx.send(next);
                        wake();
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
        if let Some(dir) = self.terminals.events_dir().cloned() {
            match write_approval_response(
                &dir,
                &req.parent_terminal_id,
                &req.run_id,
                &req.request_id,
                approved,
            ) {
                Ok(()) => {
                    let verb = if approved { "Approved" } else { "Denied" };
                    let cmd_preview: String = req.command.chars().take(72).collect();
                    let suffix = if req.command.chars().count() > 72 {
                        "…"
                    } else {
                        ""
                    };
                    self.status_message = Some(format!(
                        "{verb} subagent {} command: {cmd_preview}{suffix}",
                        req.run_id
                    ));
                }
                Err(err) => {
                    self.status_message = Some(format!("Approval relay failed: {err}"));
                }
            }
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
            let outcome = settle_dispatch_task(
                task,
                worker_id,
                &worker.tool_outcomes,
                ended_cleanly,
                interrupted,
            );
            self.status_message = Some(format!(
                "Worker {worker_id} settled ({outcome:?}): {}",
                worker.task_text
            ));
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
                self.status_message = Some(err);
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
                    self.status_message = Some(err);
                    return;
                }
            };
        self.dispatch_chosen_plan_tasks(chosen);
    }

    fn dispatch_chosen_plan_tasks(&mut self, chosen: Vec<PlanTask>) {
        if chosen.is_empty() {
            return;
        }
        let Some(parent_tid) = self
            .terminals
            .active_tab()
            .filter(|t| t.exited_code.is_none())
            .map(|t| t.id.clone())
        else {
            self.status_message = Some("Open an active terminal before dispatching tasks".into());
            return;
        };
        let mut jobs: Vec<(String, PlanTask)> = Vec::new();
        for task in chosen {
            self.plan_board_ui.next_worker_seq += 1;
            let wid = format!("{parent_tid}:w{}", self.plan_board_ui.next_worker_seq);
            jobs.push((wid, task));
        }

        let mut briefings = Vec::new();
        for (wid, task) in &jobs {
            let model = dispatch_worker_model(task, None);
            let mut brief = format_dispatch_briefing(wid, task, &jobs);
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
                    task_text: task.text.clone(),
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
        self.status_message = Some(format!("Dispatched {} plan worker(s)", jobs.len()));
    }

    fn normalize_plan_rel_path(&self, raw: &str) -> String {
        let p = PathBuf::from(raw.trim());
        if p.is_absolute()
            && let Some(root) = self.active_root()
            && let Ok(rel) = p.strip_prefix(&root)
        {
            return rel.to_string_lossy().replace('\\', "/");
        }
        raw.trim().replace('\\', "/")
    }
}
