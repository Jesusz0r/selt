//! Cross-project Attention aggregation, real per-project work counters, and
//! non-blocking native OS desktop notifications (`v0.1.80:electron/attention-notifier.ts`).

use std::collections::HashSet;
use std::time::{Duration, Instant};

use rune::tok::{TextStyle, radius};
use rune::{Color, Cursor, El, Icon, Shadow, Tx, col, el, icon, row, text};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::verify::VerifyState;
use selt_shared::preferences::{AlertSound, SoundEvent, ThemeId};
use selt_shared::project_keys::canonicalize_project_key;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::theme::SeltPalette;
use crate::unsaved::GENERAL_WORKSPACE_KEY;

const OS_NOTIFY_COOLDOWN: Duration = Duration::from_secs(15);
const SOUND_EVENT_COOLDOWN: Duration = Duration::from_secs(5);
const GLOBAL_SOUND_COOLDOWN: Duration = Duration::from_secs(3);
const MAX_STACKED_TOASTS: usize = 3;

static TOAST_CLOSE_ICON: Icon = Icon {
    name: "toast-close",
    view: 24.0,
    body: r#"<path d="M6.5 6.5l11 11M17.5 6.5l-11 11" fill="none" stroke="currentColor" stroke-width="2.0" stroke-linecap="round"/>"#,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastTone {
    Info,
    Success,
    Warning,
    Error,
}

impl ToastTone {
    pub(crate) const fn auto_dismiss(self) -> Duration {
        match self {
            Self::Info | Self::Success => Duration::from_millis(3500),
            Self::Warning => Duration::from_millis(5500),
            Self::Error => Duration::from_secs(8),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ToastAction {
    Terminal(String),
    PreviewHandoff(String),
    Schedule(String),
}

#[derive(Clone, Debug)]
pub(crate) struct StackedToast {
    pub(crate) id: u64,
    pub(crate) tone: ToastTone,
    pub(crate) title: Option<&'static str>,
    pub(crate) message: String,
    pub(crate) created_at: Instant,
    pub(crate) dedup_key: Option<String>,
    pub(crate) action: Option<ToastAction>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttentionKind {
    Blocked,
    RunFailed,
    SubagentApproval,
    PreviewHandoff,
    VerifyFailed,
    PlanAttention,
    MissedSchedule,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttentionEntry {
    pub(crate) kind: AttentionKind,
    pub(crate) key: String,
    pub(crate) project_key: String,
    pub(crate) project_name: String,
    pub(crate) terminal_id: String,
    pub(crate) target_id: Option<String>,
    pub(crate) title: String,
    pub(crate) summary: String,
}

/// Build the global cross-project Attention list covering blocked agents,
/// failed agent runs, pending subagent approvals, pending Web Preview handoffs,
/// failed/timed-out Verify runs, active/blocked Plan Board items, and missed schedules.
pub(crate) fn collect_attention_entries(state: &AppState) -> Vec<AttentionEntry> {
    let mut entries = Vec::new();
    let project_name_for = |proj_key: &str| -> String {
        if proj_key == GENERAL_WORKSPACE_KEY || proj_key == "__default__" || proj_key == "general" {
            return "General".to_string();
        }
        state
            .workspace
            .projects()
            .iter()
            .find(|p| p.storage_key == proj_key)
            .map(|p| p.name.clone())
            .unwrap_or_else(|| "Workspace".to_string())
    };
    let terminal_project_key = |tid: &str| -> String {
        state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == tid)
            .map(|t| canonicalize_project_key(&t.project_key))
            .unwrap_or_else(|| canonicalize_project_key(&state.active_project_key()))
    };

    // 1. Blocked agent terminals across all open projects.
    for item in state.terminals.activity.attention_items() {
        let project_key = terminal_project_key(&item.terminal_id);
        entries.push(AttentionEntry {
            kind: AttentionKind::Blocked,
            key: format!("blocked::{}", item.terminal_id),
            project_name: project_name_for(&project_key),
            project_key,
            terminal_id: item.terminal_id,
            target_id: None,
            title: "Agent blocked".to_string(),
            summary: item.summary,
        });
    }

    // 2. Failed agent runs that have not been acknowledged or restarted yet.
    for tab in &state.terminals.tabs {
        if let Some(act) = state.terminals.activity.activity_for(&tab.id)
            && act.status != ActivityStatus::Blocked
            && let Some(reason) = &act.last_failure
        {
            let project_key = canonicalize_project_key(&tab.project_key);
            entries.push(AttentionEntry {
                kind: AttentionKind::RunFailed,
                key: format!("run-failed::{}", tab.id),
                project_name: project_name_for(&project_key),
                project_key,
                terminal_id: tab.id.clone(),
                target_id: None,
                title: "Agent run failed".to_string(),
                summary: reason.clone(),
            });
        }
    }

    // 3. Pending background subagent approval requests.
    for req in &state.plan_board_ui.pending_approvals {
        let project_key = terminal_project_key(&req.parent_terminal_id);
        let summary = if !req.command.trim().is_empty() {
            req.command.clone()
        } else {
            req.reason.clone()
        };
        entries.push(AttentionEntry {
            kind: AttentionKind::SubagentApproval,
            key: format!(
                "subagent-approval::{}::{}",
                req.parent_terminal_id, req.request_id
            ),
            project_name: project_name_for(&project_key),
            project_key,
            terminal_id: req.parent_terminal_id.clone(),
            target_id: Some(req.request_id.clone()),
            title: format!("Subagent {} approval", req.run_id),
            summary,
        });
    }

    // 4. Pending Web Preview handoffs awaiting user Continue/Cancel.
    for session in state.previews.sessions() {
        if let Some(handoff) = &session.state.handoff {
            let project_key = canonicalize_project_key(&session.state.project_id);
            let summary = if handoff.reason.trim().is_empty() {
                "Manual action required in Web Preview".to_string()
            } else {
                handoff.reason.clone()
            };
            entries.push(AttentionEntry {
                kind: AttentionKind::PreviewHandoff,
                key: format!(
                    "preview-handoff::{}::{}",
                    session.state.preview_id, handoff.id
                ),
                project_name: project_name_for(&project_key),
                project_key,
                terminal_id: String::new(),
                target_id: Some(session.state.preview_id.clone()),
                title: "Web Preview handoff".to_string(),
                summary,
            });
        }
    }

    // 5. Failed or timed-out Verify runs across all terminals.
    for tab in &state.terminals.tabs {
        let info = state.verify.info_for(&tab.id);
        if matches!(info.state, VerifyState::Fail | VerifyState::Timeout) {
            let label = if info.state == VerifyState::Timeout {
                "Verify timed out"
            } else {
                "Verify failed"
            };
            let exit_note = info
                .result
                .as_ref()
                .and_then(|r| r.exit_code)
                .map(|c| format!(" (exit {c})"))
                .unwrap_or_default();
            let cmd = info.command.as_deref().unwrap_or("verify");
            let project_key = canonicalize_project_key(&tab.project_key);
            entries.push(AttentionEntry {
                kind: AttentionKind::VerifyFailed,
                key: format!("verify::{}::{:?}", tab.id, info.run_id),
                project_name: project_name_for(&project_key),
                project_key,
                terminal_id: tab.id.clone(),
                target_id: None,
                title: label.to_string(),
                summary: format!("{cmd}{exit_note}"),
            });
        }
    }

    // 6. Stale or unverified Plan Board active tasks across all open projects.
    let active_proj_key = state.active_project_key();
    let active_tab_non_candidate = state
        .terminals
        .active_tab()
        .filter(|t| {
            t.project_key == active_proj_key
                && t.exited_code.is_none()
                && !state.worldlines.is_candidate_terminal(&t.id)
        })
        .map(|t| t.id.clone());
    for proj in state.workspace.projects() {
        let fallback_tid = if proj.storage_key == active_proj_key
            && let Some(ref tid) = active_tab_non_candidate
        {
            tid.clone()
        } else {
            state
                .terminals
                .tabs
                .iter()
                .find(|t| {
                    t.project_key == proj.storage_key
                        && t.exited_code.is_none()
                        && !state.worldlines.is_candidate_terminal(&t.id)
                })
                .map(|t| t.id.clone())
                .unwrap_or_default()
        };
        for (idx, task) in state
            .tasks_for_project(&proj.storage_key)
            .iter()
            .enumerate()
        {
            if task.state != PlanTaskState::Done
                && let Some(ref reason) = task.blocked_reason
            {
                let tid = task
                    .owner_terminal_id
                    .clone()
                    .unwrap_or_else(|| fallback_tid.clone());
                entries.push(AttentionEntry {
                    kind: AttentionKind::PlanAttention,
                    key: format!("plan-blocked::{}::{idx}", proj.storage_key),
                    project_key: proj.storage_key.clone(),
                    project_name: proj.name.clone(),
                    terminal_id: tid,
                    target_id: None,
                    title: format!("Plan task #{} blocked", idx + 1),
                    summary: format!("{}: {reason}", task.text),
                });
                continue;
            }
            let owner_tid = task.owner_terminal_id.as_deref().unwrap_or(&fallback_tid);
            if task.state == PlanTaskState::Active
                && !owner_tid.is_empty()
                && matches!(
                    state.verify.info_for(owner_tid).state,
                    VerifyState::Fail | VerifyState::Timeout
                )
            {
                entries.push(AttentionEntry {
                    kind: AttentionKind::PlanAttention,
                    key: format!("plan::{}::{idx}", proj.storage_key),
                    project_key: proj.storage_key.clone(),
                    project_name: proj.name.clone(),
                    terminal_id: owner_tid.to_string(),
                    target_id: None,
                    title: format!("Plan task #{} needs attention", idx + 1),
                    summary: task.text.clone(),
                });
            }
        }
    }

    // 7. Missed scheduled tasks.
    for task in state.schedules_ui.store.tasks() {
        if let Some(missed_at) = task.missed_at_ms {
            let project_key = canonicalize_project_key(&task.project_key);
            entries.push(AttentionEntry {
                kind: AttentionKind::MissedSchedule,
                key: format!("missed-schedule::{}::{missed_at}", task.id),
                project_name: project_name_for(&project_key),
                project_key,
                terminal_id: String::new(),
                target_id: Some(task.id.clone()),
                title: "Missed scheduled task".to_string(),
                summary: task.title.clone(),
            });
        }
    }

    entries
}

/// Real per-project `(working, attention)` counts across all projects
/// (including `"__general__"` for the standalone workspace).
pub(crate) fn project_work_counts(
    state: &AppState,
    project_key: &str,
    entries: &[AttentionEntry],
) -> (usize, usize) {
    let canonical = canonicalize_project_key(project_key);
    let mut working = 0usize;
    for tab in &state.terminals.tabs {
        if tab.exited_code.is_none()
            && canonicalize_project_key(&tab.project_key) == canonical
            && state
                .terminals
                .activity
                .activity_for(&tab.id)
                .is_some_and(|a| a.status == ActivityStatus::Working)
        {
            working += 1;
        }
    }
    let attention = entries
        .iter()
        .filter(|e| canonicalize_project_key(&e.project_key) == canonical)
        .count();
    (working, attention)
}

fn is_attention_dedup_key(key: &str) -> bool {
    key.starts_with("blocked::")
        || key.starts_with("run-failed::")
        || key.starts_with("subagent-approval::")
        || key.starts_with("preview-handoff::")
        || key.starts_with("verify::")
        || key.starts_with("plan-blocked::")
        || key.starts_with("plan::")
        || key.starts_with("missed-schedule::")
}

impl AppState {
    pub(crate) fn dispatch_os_notification(
        &mut self,
        dedup_key: &str,
        title: &str,
        body: &str,
        target: Option<&str>,
    ) {
        if self.prefs.notify_only_when_unfocused && self.window_focused {
            return;
        }
        let now = Instant::now();
        if self
            .os_notify_cooldowns
            .get(dedup_key)
            .is_some_and(|last| now.duration_since(*last) < OS_NOTIFY_COOLDOWN)
        {
            return;
        }
        self.os_notify_cooldowns.insert(dedup_key.to_string(), now);
        #[cfg(test)]
        self.dispatched_os_notifications.push((
            dedup_key.to_string(),
            title.to_string(),
            body.to_string(),
            target.map(ToOwned::to_owned),
        ));
        if !cfg!(test) && !std::env::args().any(|a| a == "--snap" || a == "--scene") {
            selt_runtime::os_notify::send_os_notification(title, body, target, Some(dedup_key));
        }
    }

    pub(crate) fn dispatch_sound_alert(&mut self, event: SoundEvent) {
        let Some(sound) = selt_runtime::sound::resolve_alert_sound(
            &self.prefs.sound_alerts,
            event,
            self.window_focused,
        ) else {
            return;
        };
        let now = Instant::now();
        if self
            .last_sound_at
            .is_some_and(|last| now.duration_since(last) < GLOBAL_SOUND_COOLDOWN)
        {
            return;
        }
        if self
            .sound_cooldowns
            .get(&event)
            .is_some_and(|last| now.duration_since(*last) < SOUND_EVENT_COOLDOWN)
        {
            return;
        }
        self.last_sound_at = Some(now);
        self.sound_cooldowns.insert(event, now);
        #[cfg(test)]
        self.dispatched_sounds.push((event, sound));
        if !cfg!(test) && !std::env::args().any(|a| a == "--snap" || a == "--scene") {
            selt_runtime::sound::play_alert_sound(sound);
        }
    }

    pub(crate) fn preview_alert_sound(&mut self, sound: AlertSound) {
        if sound == AlertSound::Off {
            return;
        }
        #[cfg(test)]
        self.previewed_sounds.push(sound);
        if !cfg!(test) && !std::env::args().any(|a| a == "--snap" || a == "--scene") {
            selt_runtime::sound::play_alert_sound(sound);
        }
    }

    /// True when the user is currently viewing and focused on `terminal_id`.
    pub(crate) fn is_terminal_focused(&self, terminal_id: &str) -> bool {
        self.window_focused
            && self.show_terminal
            && !matches!(
                self.active_modal,
                ActiveModal::Settings | ActiveModal::Palette | ActiveModal::SubagentInspector
            )
            && !self.palette.open
            && self
                .terminals
                .active_tab()
                .is_some_and(|t| t.id == terminal_id && t.project_key == self.active_project_key())
    }

    pub(crate) fn is_preview_tab_focused(&self, preview_id: &str) -> bool {
        self.window_focused
            && !self.terminal_fullscreen
            && self.right_pane == RightPane::Preview
            && self.active_preview_id().as_deref() == Some(preview_id)
    }

    pub(crate) fn is_schedules_pane_focused(&self) -> bool {
        self.window_focused && !self.terminal_fullscreen && self.right_pane == RightPane::Schedules
    }

    fn retain_toasts_and_clear_os(&mut self, mut keep: impl FnMut(&StackedToast) -> bool) -> bool {
        let mut removed_keys = Vec::new();
        let before = self.stacked_toasts.len();
        self.stacked_toasts.retain(|t| {
            if keep(t) {
                true
            } else {
                if let Some(key) = &t.dedup_key {
                    removed_keys.push(key.clone());
                }
                false
            }
        });
        if !cfg!(test) && !removed_keys.is_empty() {
            selt_runtime::os_notify::remove_delivered_os_notifications(&removed_keys);
        }
        self.stacked_toasts.len() != before
    }

    pub(crate) fn clear_toasts_for_terminal(&mut self, terminal_id: &str) -> bool {
        self.retain_toasts_and_clear_os(
            |t| !matches!(&t.action, Some(ToastAction::Terminal(tid)) if tid == terminal_id),
        )
    }

    pub(crate) fn clear_toasts_for_preview(&mut self, preview_id: &str) -> bool {
        self.retain_toasts_and_clear_os(
            |t| !matches!(&t.action, Some(ToastAction::PreviewHandoff(pid)) if pid == preview_id),
        )
    }

    pub(crate) fn clear_toasts_for_schedule(&mut self, schedule_id: &str) -> bool {
        self.retain_toasts_and_clear_os(
            |t| !matches!(&t.action, Some(ToastAction::Schedule(sid)) if sid == schedule_id),
        )
    }

    pub(crate) fn clear_focused_toasts(&mut self) -> bool {
        let mut cleared = false;
        if let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone())
            && self.is_terminal_focused(&tid)
        {
            cleared |= self.clear_toasts_for_terminal(&tid);
        }
        if let Some(pid) = self.active_preview_id()
            && self.is_preview_tab_focused(&pid)
        {
            cleared |= self.clear_toasts_for_preview(&pid);
        }
        if self.is_schedules_pane_focused() {
            cleared |= self.retain_toasts_and_clear_os(|t| {
                !matches!(&t.action, Some(ToastAction::Schedule(_)))
            });
        }
        cleared
    }

    pub(crate) fn sync_attention_and_notifications(&mut self) {
        let entries = collect_attention_entries(self);
        let verify_failed_terminals: HashSet<String> = entries
            .iter()
            .filter(|e| e.kind == AttentionKind::VerifyFailed && !e.terminal_id.is_empty())
            .map(|e| e.terminal_id.clone())
            .collect();
        let mut live_keys = HashSet::new();

        for entry in &entries {
            live_keys.insert(entry.key.clone());
            if self.seen_attention_keys.insert(entry.key.clone()) {
                if entry.kind == AttentionKind::PlanAttention
                    && !entry.terminal_id.is_empty()
                    && verify_failed_terminals.contains(&entry.terminal_id)
                {
                    continue;
                }
                let allow = match entry.kind {
                    AttentionKind::Blocked
                    | AttentionKind::RunFailed
                    | AttentionKind::SubagentApproval
                    | AttentionKind::PreviewHandoff
                    | AttentionKind::PlanAttention
                    | AttentionKind::MissedSchedule => self.prefs.notify_on_blocked,
                    AttentionKind::VerifyFailed => self.prefs.notify_on_verify,
                };
                let has_terminal = !entry.terminal_id.is_empty();
                let is_handoff = entry.kind == AttentionKind::PreviewHandoff;
                let viewing_handoff_tab = is_handoff
                    && entry
                        .target_id
                        .as_deref()
                        .is_some_and(|pid| self.is_preview_tab_focused(pid));
                let viewing_schedules =
                    entry.kind == AttentionKind::MissedSchedule && self.is_schedules_pane_focused();
                let should_notify = allow
                    && !viewing_handoff_tab
                    && !viewing_schedules
                    && (!has_terminal || !self.is_terminal_focused(&entry.terminal_id));
                if should_notify {
                    let sound_event = match entry.kind {
                        AttentionKind::Blocked
                        | AttentionKind::SubagentApproval
                        | AttentionKind::PreviewHandoff => SoundEvent::Blocked,
                        AttentionKind::RunFailed => SoundEvent::RunFailed,
                        AttentionKind::VerifyFailed | AttentionKind::PlanAttention => {
                            SoundEvent::VerifyFailed
                        }
                        AttentionKind::MissedSchedule => SoundEvent::Scheduled,
                    };
                    self.dispatch_sound_alert(sound_event);

                    let (tone, toast_title, action, os_target) = match entry.kind {
                        AttentionKind::RunFailed => (
                            ToastTone::Error,
                            "Run failed",
                            Some(ToastAction::Terminal(entry.terminal_id.clone())),
                            Some(entry.terminal_id.clone()),
                        ),
                        AttentionKind::VerifyFailed => (
                            ToastTone::Error,
                            "Verify failed",
                            Some(ToastAction::Terminal(entry.terminal_id.clone())),
                            Some(entry.terminal_id.clone()),
                        ),
                        AttentionKind::SubagentApproval => (
                            ToastTone::Warning,
                            "Approval needed",
                            Some(ToastAction::Terminal(entry.terminal_id.clone())),
                            Some(entry.terminal_id.clone()),
                        ),
                        AttentionKind::Blocked => (
                            ToastTone::Warning,
                            "Needs attention",
                            Some(ToastAction::Terminal(entry.terminal_id.clone())),
                            Some(entry.terminal_id.clone()),
                        ),
                        AttentionKind::PlanAttention => (
                            ToastTone::Warning,
                            "Plan needs attention",
                            has_terminal.then(|| ToastAction::Terminal(entry.terminal_id.clone())),
                            has_terminal.then(|| entry.terminal_id.clone()),
                        ),
                        AttentionKind::PreviewHandoff => (
                            ToastTone::Warning,
                            "Preview handoff",
                            entry.target_id.clone().map(ToastAction::PreviewHandoff),
                            entry.target_id.as_deref().map(|p| format!("preview:{p}")),
                        ),
                        AttentionKind::MissedSchedule => (
                            ToastTone::Warning,
                            "Missed schedule",
                            entry.target_id.clone().map(ToastAction::Schedule),
                            entry.target_id.as_deref().map(|s| format!("schedule:{s}")),
                        ),
                    };
                    let body = format!("{}: {}", entry.title, entry.summary);
                    self.push_actionable_toast(
                        tone,
                        toast_title,
                        body.clone(),
                        Some(entry.key.clone()),
                        action,
                    );
                    self.dispatch_os_notification(
                        &entry.key,
                        &format!("Selt · {}", entry.project_name),
                        &body,
                        os_target.as_deref(),
                    );
                }
            }
        }
        self.seen_attention_keys.retain(|k| live_keys.contains(k));

        // Detect clean agent run completions (`Working` -> `Idle`) for `notify_on_task_done`.
        let mut currently_working = HashSet::new();
        let active_focused_id = self
            .terminals
            .active_tab()
            .filter(|t| self.is_terminal_focused(&t.id))
            .map(|t| t.id.clone());
        let mut completed_tabs: Vec<(String, String)> = Vec::new();
        for tab in &self.terminals.tabs {
            if let Some(act) = self.terminals.activity.activity_for(&tab.id) {
                if tab.exited_code.is_none() && act.status == ActivityStatus::Working {
                    currently_working.insert(tab.id.clone());
                } else if act.status == ActivityStatus::Idle
                    && act.last_failure.is_none()
                    && !act.last_interrupted
                    && self.previously_working_terminals.contains(&tab.id)
                    && tab.handoff_parent.is_none()
                    && active_focused_id.as_deref() != Some(tab.id.as_str())
                {
                    completed_tabs.push((tab.id.clone(), tab.title.clone()));
                }
            }
        }
        if !completed_tabs.is_empty() {
            self.dispatch_sound_alert(SoundEvent::TaskDone);
            if self.prefs.notify_on_task_done {
                for (tab_id, tab_title) in completed_tabs {
                    let key = format!("done::{tab_id}");
                    let summary = format!("{tab_title} finished its turn");
                    self.push_actionable_toast(
                        ToastTone::Success,
                        "Turn finished",
                        summary.clone(),
                        Some(key.clone()),
                        Some(ToastAction::Terminal(tab_id.clone())),
                    );
                    self.dispatch_os_notification(
                        &key,
                        "Selt · Task Done",
                        &summary,
                        Some(&tab_id),
                    );
                }
            }
        }
        self.previously_working_terminals = currently_working;

        // Auto-clear resolved or newly-focused actionable toasts from the stack + OS center.
        let focused_tid = self
            .terminals
            .active_tab()
            .filter(|t| self.is_terminal_focused(&t.id))
            .map(|t| t.id.clone());
        let focused_preview_id = (self.window_focused
            && !self.terminal_fullscreen
            && self.right_pane == RightPane::Preview)
            .then(|| self.active_preview_id())
            .flatten();
        let schedules_focused = self.is_schedules_pane_focused();
        self.retain_toasts_and_clear_os(|toast| {
            let should_clear = match &toast.action {
                Some(ToastAction::Terminal(tid))
                    if focused_tid.as_deref() == Some(tid.as_str()) =>
                {
                    true
                }
                Some(ToastAction::PreviewHandoff(pid))
                    if focused_preview_id.as_deref() == Some(pid.as_str()) =>
                {
                    true
                }
                Some(ToastAction::Schedule(_)) if schedules_focused => true,
                _ => {
                    matches!(toast.tone, ToastTone::Warning | ToastTone::Error)
                        && toast
                            .dedup_key
                            .as_deref()
                            .is_some_and(|k| is_attention_dedup_key(k) && !live_keys.contains(k))
                }
            };
            !should_clear
        });
    }

    pub(crate) fn notify_verify_finished(&mut self, terminal_id: &str) {
        let info = self.verify.info_for(terminal_id);
        if info.state != VerifyState::Pass {
            return;
        }
        let key = format!("verify-pass::{terminal_id}::{:?}", info.run_id);
        if self.seen_verify_pass_keys.len() > 256 {
            self.seen_verify_pass_keys.clear();
        }
        if !self.seen_verify_pass_keys.insert(key) {
            return;
        }
        if self.prefs.notify_on_verify && !self.is_terminal_focused(terminal_id) {
            self.dispatch_sound_alert(SoundEvent::VerifyPassed);
        }
    }

    fn push_toast_inner(
        &mut self,
        tone: ToastTone,
        title: Option<&'static str>,
        message: String,
        dedup_key: Option<String>,
        action: Option<ToastAction>,
    ) {
        // Coalesce by stable dedup_key when present, otherwise by identical visible content.
        self.stacked_toasts
            .retain(|t| match (&dedup_key, &t.dedup_key) {
                (Some(a), Some(b)) => a != b,
                _ => {
                    !(t.tone == tone
                        && t.title == title
                        && t.message == message
                        && t.action == action)
                }
            });
        self.toast_seq = self.toast_seq.wrapping_add(1);
        self.stacked_toasts.push(StackedToast {
            id: self.toast_seq,
            tone,
            title,
            message,
            created_at: Instant::now(),
            dedup_key,
            action,
        });
        while self.stacked_toasts.len() > MAX_STACKED_TOASTS {
            self.stacked_toasts.remove(0);
        }
    }

    pub(crate) fn push_actionable_toast(
        &mut self,
        tone: ToastTone,
        title: &'static str,
        message: impl Into<String>,
        dedup_key: Option<String>,
        action: Option<ToastAction>,
    ) {
        self.push_toast_inner(tone, Some(title), message.into(), dedup_key, action);
    }

    pub(crate) fn push_toast(&mut self, tone: ToastTone, message: impl Into<String>) {
        self.push_toast_inner(tone, None, message.into(), None, None);
    }

    pub(crate) fn push_info_toast(&mut self, message: impl Into<String>) {
        self.push_toast(ToastTone::Info, message);
    }

    pub(crate) fn push_success_toast(&mut self, message: impl Into<String>) {
        self.push_toast(ToastTone::Success, message);
    }

    pub(crate) fn dismiss_stacked_toast(&mut self, id: u64) {
        self.retain_toasts_and_clear_os(|t| t.id != id);
    }

    pub(crate) fn expire_old_toasts(&mut self) -> bool {
        let now = Instant::now();
        let before = self.stacked_toasts.len();
        self.stacked_toasts
            .retain(|t| now.saturating_duration_since(t.created_at) < t.tone.auto_dismiss());
        self.stacked_toasts.len() != before
    }

    pub(crate) fn next_toast_expiry_delay(&self) -> Option<Duration> {
        let now = Instant::now();
        let mut min_remaining: Option<Duration> = None;
        for toast in &self.stacked_toasts {
            let rem = toast
                .tone
                .auto_dismiss()
                .saturating_sub(now.saturating_duration_since(toast.created_at));
            min_remaining = Some(min_remaining.map_or(rem, |m| m.min(rem)));
        }
        min_remaining.map(|rem| {
            rem.saturating_add(Duration::from_millis(15))
                .max(Duration::from_millis(25))
        })
    }

    pub(crate) fn focus_toast_action(&mut self, action: &ToastAction, tx: &mut Tx) {
        match action {
            ToastAction::Terminal(term_id) => {
                self.focus_attention_terminal(term_id);
                self.focus_terminal_if_visible(tx);
            }
            ToastAction::PreviewHandoff(pid) => {
                self.focus_preview_handoff_by_id(pid);
                tx.focus("preview-canvas", false);
            }
            ToastAction::Schedule(sid) => {
                if let Some(proj_key) = self
                    .schedules_ui
                    .store
                    .tasks()
                    .iter()
                    .find(|t| t.id == *sid)
                    .map(|t| t.project_key.clone())
                {
                    self.select_project_by_key(&proj_key);
                }
                self.open_schedules_panel();
                self.close_active_modal();
                self.palette.close();
                self.terminal_chooser.close();
                self.clear_toasts_for_schedule(sid);
            }
        }
    }

    pub(crate) fn focus_notification_target(&mut self, target: &str, tx: &mut Tx) {
        let action = if let Some(pid) = target.strip_prefix("preview:") {
            ToastAction::PreviewHandoff(pid.to_string())
        } else if let Some(sid) = target.strip_prefix("schedule:") {
            ToastAction::Schedule(sid.to_string())
        } else {
            ToastAction::Terminal(target.to_string())
        };
        self.focus_toast_action(&action, tx);
    }

    fn select_project_by_key(&mut self, proj_key: &str) {
        let canonical = canonicalize_project_key(proj_key);
        if canonical == GENERAL_WORKSPACE_KEY {
            self.select_general_workspace();
        } else if let Some(idx) = self
            .workspace
            .projects()
            .iter()
            .position(|p| p.storage_key == canonical)
        {
            self.select_project_index(idx);
        }
    }

    pub(crate) fn focus_attention_entry(&mut self, entry: &AttentionEntry) {
        match entry.kind {
            AttentionKind::Blocked => {
                self.focus_attention_terminal(&entry.terminal_id);
            }
            AttentionKind::RunFailed => {
                self.focus_attention_terminal(&entry.terminal_id);
                self.terminals.activity.clear_failure(&entry.terminal_id);
            }
            AttentionKind::SubagentApproval => {
                self.plan_board_ui.selected_approval_request_id = entry.target_id.clone();
                self.focus_attention_terminal(&entry.terminal_id);
            }
            AttentionKind::PreviewHandoff => {
                if let Some(pid) = entry.target_id.as_deref() {
                    self.focus_preview_handoff_by_id(pid);
                } else {
                    self.select_project_by_key(&entry.project_key);
                    self.set_terminal_fullscreen(false);
                    self.set_right_pane(RightPane::Preview);
                    self.active_pane = ActivePane::Preview;
                    if self.active_modal == ActiveModal::Attention {
                        self.close_active_modal();
                    }
                    self.previews.sync_tab_visibility(true);
                    let _ = self.sync_preview_pixels();
                }
            }
            AttentionKind::VerifyFailed => {
                self.focus_attention_terminal(&entry.terminal_id);
                self.open_checks_panel();
                self.checks_ui.show_report = true;
            }
            AttentionKind::PlanAttention => {
                if entry.terminal_id.is_empty()
                    || !self
                        .terminals
                        .tabs
                        .iter()
                        .any(|t| t.id == entry.terminal_id)
                {
                    self.select_project_by_key(&entry.project_key);
                }
                self.focus_attention_terminal(&entry.terminal_id);
                self.open_plan_board_panel();
            }
            AttentionKind::MissedSchedule => {
                self.select_project_by_key(&entry.project_key);
                self.open_schedules_panel();
                if self.active_modal == ActiveModal::Attention {
                    self.close_active_modal();
                }
            }
        }
    }

    pub(crate) fn focus_preview_handoff_by_id(&mut self, preview_id: &str) {
        if let Some(proj_key) = self
            .previews
            .sessions()
            .iter()
            .find(|s| s.state.preview_id == preview_id)
            .map(|s| s.state.project_id.clone())
        {
            self.select_project_by_key(&proj_key);
        }
        if let Some(idx) = self
            .previews
            .sessions()
            .iter()
            .position(|s| s.state.preview_id == preview_id)
        {
            self.previews.activate_tab(idx);
        }
        self.set_terminal_fullscreen(false);
        self.set_right_pane(RightPane::Preview);
        self.active_pane = ActivePane::Preview;
        self.close_active_modal();
        self.palette.close();
        self.terminal_chooser.close();
        self.clear_toasts_for_preview(preview_id);
        self.previews.sync_tab_visibility(true);
        let _ = self.sync_preview_pixels();
    }

    pub(crate) fn focus_attention_terminal(&mut self, terminal_id: &str) {
        if let Some((proj_key, tab_cwd)) = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .map(|t| (t.project_key.clone(), t.cwd.clone()))
        {
            if let Some(idx) = self
                .workspace
                .projects()
                .iter()
                .position(|p| p.storage_key == proj_key)
            {
                self.select_project_index(idx);
            } else if proj_key == GENERAL_WORKSPACE_KEY {
                self.select_general_workspace();
            } else if tab_cwd.is_dir() && self.open_project_dir(&tab_cwd).is_ok() {
                let new_key = self.active_project_key();
                if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == terminal_id) {
                    tab.project_key = new_key;
                }
                crate::terminal_chooser::sync_terminals_for_active_project(self);
            } else {
                if let Some(tab) = self.terminals.tabs.iter_mut().find(|t| t.id == terminal_id) {
                    tab.project_key = GENERAL_WORKSPACE_KEY.to_string();
                }
                self.select_general_workspace();
            }
        }
        self.terminals.activate_by_id(terminal_id);
        self.terminals.activity.clear_failure(terminal_id);
        self.set_terminal_fullscreen(false);
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.close_active_modal();
        self.palette.close();
        self.terminal_chooser.close();
        self.clear_toasts_for_terminal(terminal_id);
        self.sync_attention_and_notifications();
    }
}

fn toast_tone_colors(tone: ToastTone, p: SeltPalette) -> (Color, Color) {
    match tone {
        ToastTone::Info => (p.text_dim, p.border.alpha(0.55)),
        ToastTone::Success => (p.green, p.green.alpha(0.35)),
        ToastTone::Warning => (p.yellow, p.yellow.alpha(0.35)),
        ToastTone::Error => (p.red, p.red.alpha(0.35)),
    }
}

fn toast_card_style(card: El, width: f32, tone: ToastTone, p: SeltPalette, is_light: bool) -> El {
    let (_, border_color) = toast_tone_colors(tone, p);
    let (contact_alpha, ambient_alpha) = if is_light { (0.08, 0.14) } else { (0.28, 0.42) };
    card.w(width)
        .max_w(width)
        .min_w(0.0)
        .hit()
        .preserve_focus_on_press(true)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, border_color)
        .box_shadow(Shadow {
            x: 0.0,
            y: 2.0,
            blur: if is_light { 6.0 } else { 8.0 },
            spread: 0.0,
            color: Color::BLACK.alpha(contact_alpha),
            inset: false,
        })
        .box_shadow(Shadow {
            x: 0.0,
            y: if is_light { 10.0 } else { 12.0 },
            blur: if is_light { 24.0 } else { 28.0 },
            spread: -4.0,
            color: Color::BLACK.alpha(ambient_alpha),
            inset: false,
        })
}

fn toast_status_dot(tone: ToastTone, p: SeltPalette) -> El {
    let (dot_color, _) = toast_tone_colors(tone, p);
    el().size(6.0, 6.0)
        .shrink_by(0.0)
        .radius(999.0)
        .fill(dot_color)
}

fn toast_close_button(
    key: impl Into<String>,
    a11y_label: &'static str,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    el().key(key.into())
        .role("button")
        .label(a11y_label)
        .focusable(true)
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .hover(p.bg_hover)
        .on_press(on_press)
        .child(
            icon(&TOAST_CLOSE_ICON, 12.0)
                .color(p.text_dim.alpha(0.75))
                .a11y_hidden(),
        )
}

pub(crate) fn stacked_toasts_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.stacked_toasts.is_empty() {
        return None;
    }
    let width = (state.window_span[0] - 70.0).clamp(220.0, 340.0);
    let is_light = state.prefs.theme == ThemeId::Light;
    let body_style = TextStyle::new(12.0, 400.0).lh(17.0);
    let mut stack = col()
        .key("stacked-toasts")
        .w(width)
        .max_w(width)
        .gap(8.0)
        .pin(None, None, Some(54.0), Some(40.0));
    for toast in &state.stacked_toasts {
        let tid = toast.id;
        let copy_payload = match toast.title {
            Some(t) => format!("{t}: {}", toast.message),
            None => toast.message.clone(),
        };
        let toast_actions = row()
            .shrink_by(0.0)
            .center_y()
            .gap(2.0)
            .child(crate::copy_button::copy_icon_button::<AppState>(
                format!("stacked-toast-copy-{tid}"),
                "Copy notification",
                copy_payload,
                p,
            ))
            .child(toast_close_button(
                format!("stacked-toast-dismiss-{tid}"),
                "Dismiss notification",
                p,
                move |s: &mut AppState| s.dismiss_stacked_toast(tid),
            ));
        if toast.title.is_some() || toast.action.is_some() {
            let header_title = toast.title.unwrap_or(match toast.tone {
                ToastTone::Error => "Error",
                ToastTone::Warning => "Attention",
                ToastTone::Success => "Done",
                ToastTone::Info => "Notice",
            });
            let target_badge = match &toast.action {
                Some(ToastAction::Terminal(term_id)) => Some(term_id.clone()),
                _ => None,
            };
            let mut header_row = row()
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(7.0)
                .child(toast_status_dot(toast.tone, p))
                .child(
                    text(header_title)
                        .font(TextStyle::new(12.5, 600.0))
                        .color(p.text)
                        .shrink_by(0.0),
                );
            if let Some(badge) = target_badge {
                header_row = header_row.child(
                    text(badge)
                        .font(TextStyle::new(10.5, 400.0).mono())
                        .color(p.text_dim.alpha(0.75))
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .truncate(),
                );
            } else {
                header_row = header_row.child(el().grow(1.0));
            }

            let content = col()
                .key(format!("stacked-toast-content-{tid}"))
                .grow(1.0)
                .shrink_by(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(header_row)
                .child(
                    text(toast.message.clone())
                        .key(format!("stacked-toast-text-{tid}"))
                        .font(body_style)
                        .color(p.text.alpha(0.88))
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .max_lines(3),
                );

            let mut card = toast_card_style(
                col().key(format!("stacked-toast-{tid}")).role("status"),
                width,
                toast.tone,
                p,
                is_light,
            )
            .px(12.0)
            .py(10.0)
            .gap(6.0)
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .items_start()
                    .gap(6.0)
                    .child(content)
                    .child(toast_actions),
            );

            if let Some(action) = toast.action.clone() {
                let (a11y_label, button_label) = match &action {
                    ToastAction::Terminal(_) => ("Jump to terminal", "Open terminal →"),
                    ToastAction::PreviewHandoff(_) => ("Jump to preview", "Open preview →"),
                    ToastAction::Schedule(_) => ("Jump to schedules", "Open schedules →"),
                };
                card = card.child(
                    row().w_full().justify_end().child(
                        el().key(format!("stacked-toast-action-{tid}"))
                            .role("button")
                            .label(a11y_label)
                            .focusable(true)
                            .h(24.0)
                            .px(10.0)
                            .center()
                            .radius(6.0)
                            .continuous_corners()
                            .cursor(Cursor::Pointer)
                            .fill(p.bg_raised)
                            .hover(p.bg_hover)
                            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                                s.focus_toast_action(&action, tx);
                                s.dismiss_stacked_toast(tid);
                            })
                            .child(
                                text(button_label)
                                    .font(TextStyle::new(11.5, 500.0))
                                    .color(p.text)
                                    .a11y_hidden(),
                            ),
                    ),
                );
            }
            stack = stack.child(card);
        } else {
            let content = row()
                .key(format!("stacked-toast-content-{tid}"))
                .grow(1.0)
                .shrink_by(1.0)
                .min_w(0.0)
                .items_start()
                .gap(8.0)
                .child(toast_status_dot(toast.tone, p).mt(6.0))
                .child(
                    text(toast.message.clone())
                        .key(format!("stacked-toast-text-{tid}"))
                        .font(body_style)
                        .color(p.text.alpha(0.92))
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere()
                        .max_lines(3),
                );
            let card = toast_card_style(
                row().key(format!("stacked-toast-{tid}")).role("status"),
                width,
                toast.tone,
                p,
                is_light,
            );
            stack = stack.child(
                card.px(12.0)
                    .py(10.0)
                    .items_start()
                    .gap(6.0)
                    .child(content)
                    .child(toast_actions),
            );
        }
    }
    Some(stack)
}
