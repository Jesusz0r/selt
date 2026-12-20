//! Cross-project Attention aggregation, real per-project work counters, and
//! non-blocking native OS desktop notifications (`v0.1.80:electron/attention-notifier.ts`).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rune::tok::TextStyle;
use rune::{Color, Cursor, El, Icon, Shadow, Tx, col, el, icon, row, text};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::verify::VerifyState;
use selt_shared::preferences::{AlertSound, SoundEvent, ThemeId};
use selt_shared::project_keys::canonicalize_project_key;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane, ToastNotice};
use crate::theme::SeltPalette;
use crate::unsaved::GENERAL_WORKSPACE_KEY;

const OS_NOTIFY_COOLDOWN: Duration = Duration::from_secs(15);
const SOUND_EVENT_COOLDOWN: Duration = Duration::from_millis(1500);
const MAX_STACKED_TOASTS: usize = 4;

static TOAST_INFO_ICON: Icon = Icon {
    name: "toast-info",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M12 11v5" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><circle cx="12" cy="8" r="0.9" fill="currentColor"/>"#,
};

static TOAST_SUCCESS_ICON: Icon = Icon {
    name: "toast-success",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M8.5 12.2l2.3 2.3 4.7-4.8" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

static TOAST_WARNING_ICON: Icon = Icon {
    name: "toast-warning",
    view: 24.0,
    body: r#"<path d="M10.4 4.8L3.4 17a1.8 1.8 0 0 0 1.6 2.7h14a1.8 1.8 0 0 0 1.6-2.7l-7-12.2a1.8 1.8 0 0 0-3.2 0z" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round"/><path d="M12 9.5v4" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><circle cx="12" cy="16.2" r="0.9" fill="currentColor"/>"#,
};

static TOAST_ERROR_ICON: Icon = Icon {
    name: "toast-error",
    view: 24.0,
    body: r#"<circle cx="12" cy="12" r="8.5" fill="none" stroke="currentColor" stroke-width="1.8"/><path d="M12 8.2v4.6" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"/><circle cx="12" cy="15.8" r="0.9" fill="currentColor"/>"#,
};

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
            Self::Info | Self::Success => Duration::from_millis(4500),
            Self::Warning => Duration::from_secs(7),
            Self::Error => Duration::from_secs(10),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct StackedToast {
    pub(crate) id: u64,
    pub(crate) tone: ToastTone,
    pub(crate) message: String,
    pub(crate) created_at: Instant,
    pub(crate) preview_handoff_id: Option<String>,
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
            key: format!("blocked::{}::{}", item.terminal_id, item.summary),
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
                key: format!("run-failed::{}::{reason}", tab.id),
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
                "subagent-approval::{}::{}::{}",
                req.parent_terminal_id, req.run_id, req.request_id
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
                key: format!("verify::{}::{:?}::{:?}", tab.id, info.state, info.run_id),
                project_name: project_name_for(&project_key),
                project_key,
                terminal_id: tab.id.clone(),
                target_id: None,
                title: label.to_string(),
                summary: format!("{cmd}{exit_note}"),
            });
        }
    }

    // 6. Stale or unverified Plan Board active tasks in active project.
    if let Some(proj) = state.workspace.active_project() {
        let active_tid = state
            .terminals
            .active_tab()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        for (idx, task) in state.plan_board_ui.tasks.iter().enumerate() {
            if task.state != PlanTaskState::Done
                && let Some(ref reason) = task.blocked_reason
            {
                let tid = task
                    .owner_terminal_id
                    .clone()
                    .unwrap_or_else(|| active_tid.clone());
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
            let owner_tid = task.owner_terminal_id.as_deref().unwrap_or(&active_tid);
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

pub(crate) fn dispatch_os_notification(
    cooldowns: &mut HashMap<String, Instant>,
    dedup_key: &str,
    title: &str,
    body: &str,
    terminal_id: Option<&str>,
    only_when_unfocused: bool,
    window_focused: bool,
) {
    if cfg!(test) || std::env::args().any(|a| a == "--snap" || a == "--scene") {
        return;
    }
    if only_when_unfocused && window_focused {
        return;
    }
    let now = Instant::now();
    if cooldowns
        .get(dedup_key)
        .is_some_and(|last| now.duration_since(*last) < OS_NOTIFY_COOLDOWN)
    {
        return;
    }
    cooldowns.insert(dedup_key.to_string(), now);
    selt_runtime::os_notify::send_os_notification(title, body, terminal_id);
}

impl AppState {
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
            .sound_cooldowns
            .get(&event)
            .is_some_and(|last| now.duration_since(*last) < SOUND_EVENT_COOLDOWN)
        {
            return;
        }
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
                ActiveModal::Settings | ActiveModal::Palette
            )
            && !self.palette.open
            && self
                .terminals
                .active_tab()
                .is_some_and(|t| t.id == terminal_id && t.project_key == self.active_project_key())
    }

    pub(crate) fn sync_attention_and_notifications(&mut self) {
        let entries = collect_attention_entries(self);
        let mut live_keys = HashSet::new();
        let mut newest_toast: Option<ToastNotice> = None;

        for entry in &entries {
            live_keys.insert(entry.key.clone());
            if self.seen_attention_keys.insert(entry.key.clone()) {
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
                let allow = match entry.kind {
                    AttentionKind::Blocked
                    | AttentionKind::RunFailed
                    | AttentionKind::SubagentApproval
                    | AttentionKind::PreviewHandoff => self.prefs.notify_on_blocked,
                    AttentionKind::VerifyFailed => self.prefs.notify_on_verify,
                    AttentionKind::PlanAttention | AttentionKind::MissedSchedule => {
                        self.prefs.notify_on_task_done
                    }
                };
                let has_terminal = !entry.terminal_id.is_empty();
                let is_handoff = entry.kind == AttentionKind::PreviewHandoff;
                let viewing_handoff_tab = is_handoff
                    && entry.target_id.as_deref().is_some_and(|pid| {
                        self.window_focused
                            && !self.terminal_fullscreen
                            && self.right_pane == RightPane::Preview
                            && self.active_preview_id().as_deref() == Some(pid)
                    });
                let should_notify = allow
                    && !viewing_handoff_tab
                    && (!has_terminal || !self.is_terminal_focused(&entry.terminal_id));
                if should_notify {
                    if has_terminal {
                        let (tone, title) = match entry.kind {
                            AttentionKind::RunFailed => (ToastTone::Error, "Run failed"),
                            AttentionKind::VerifyFailed => (ToastTone::Error, "Verify failed"),
                            AttentionKind::SubagentApproval => {
                                (ToastTone::Warning, "Approval needed")
                            }
                            AttentionKind::PreviewHandoff => {
                                (ToastTone::Warning, "Preview handoff")
                            }
                            AttentionKind::MissedSchedule => {
                                (ToastTone::Warning, "Missed schedule")
                            }
                            AttentionKind::Blocked => (ToastTone::Warning, "Needs attention"),
                            AttentionKind::PlanAttention => {
                                (ToastTone::Warning, "Plan needs attention")
                            }
                        };
                        newest_toast = Some(ToastNotice::new(
                            entry.terminal_id.clone(),
                            format!("{}: {}", entry.title, entry.summary),
                            tone,
                            title,
                        ));
                    } else if is_handoff && let Some(pid) = entry.target_id.as_ref() {
                        newest_toast = Some(ToastNotice::new(
                            pid.clone(),
                            format!("{}: {}", entry.title, entry.summary),
                            ToastTone::Warning,
                            "Preview handoff",
                        ));
                    }
                    dispatch_os_notification(
                        &mut self.os_notify_cooldowns,
                        &entry.key,
                        &format!("Selt · {}", entry.project_name),
                        &format!("{}: {}", entry.title, entry.summary),
                        has_terminal.then_some(entry.terminal_id.as_str()),
                        self.prefs.notify_only_when_unfocused,
                        self.window_focused,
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
        let mut task_done_sound = false;
        for tab in &self.terminals.tabs {
            if let Some(act) = self.terminals.activity.activity_for(&tab.id) {
                if tab.exited_code.is_none() && act.status == ActivityStatus::Working {
                    currently_working.insert(tab.id.clone());
                } else if act.status == ActivityStatus::Idle
                    && act.last_failure.is_none()
                    && self.previously_working_terminals.contains(&tab.id)
                {
                    task_done_sound = true;
                    if self.prefs.notify_on_task_done
                        && active_focused_id.as_deref() != Some(tab.id.as_str())
                    {
                        let key = format!("done::{}", tab.id);
                        let summary = format!("{} finished its turn", tab.title);
                        newest_toast = Some(ToastNotice::new(
                            tab.id.clone(),
                            summary.clone(),
                            ToastTone::Success,
                            "Turn finished",
                        ));
                        dispatch_os_notification(
                            &mut self.os_notify_cooldowns,
                            &key,
                            "Selt · Task Done",
                            &summary,
                            Some(&tab.id),
                            self.prefs.notify_only_when_unfocused,
                            self.window_focused,
                        );
                    }
                }
            }
        }
        if task_done_sound {
            self.dispatch_sound_alert(SoundEvent::TaskDone);
        }
        self.previously_working_terminals = currently_working;

        if let Some(notice) = newest_toast {
            self.toast_notice = Some(notice);
        } else if let Some(cur) = &self.toast_notice {
            if cur.title == "Preview handoff" {
                let viewing = self.window_focused
                    && !self.terminal_fullscreen
                    && self.right_pane == RightPane::Preview
                    && self.active_preview_id().as_deref() == Some(cur.terminal_id.as_str());
                let still_pending = entries.iter().any(|e| {
                    e.kind == AttentionKind::PreviewHandoff
                        && e.target_id.as_deref() == Some(cur.terminal_id.as_str())
                });
                if viewing || !still_pending {
                    self.toast_notice = None;
                }
            } else if self.is_terminal_focused(&cur.terminal_id) {
                self.toast_notice = None;
            } else if !entries
                .iter()
                .any(|e| e.terminal_id == cur.terminal_id && cur.summary.contains(&e.summary))
                && !matches!(cur.tone, ToastTone::Success | ToastTone::Info)
            {
                // Keep task-done / verify-passed / scheduled toasts until auto-dismiss or manual
                // dismissal; clear resolved blocked/verify-fail toasts immediately.
                self.toast_notice = None;
            }
        }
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
        if !self.seen_verify_pass_keys.insert(key.clone()) {
            return;
        }
        self.dispatch_sound_alert(SoundEvent::VerifyPassed);
        if !self.prefs.notify_on_verify || self.is_terminal_focused(terminal_id) {
            return;
        }
        let cmd = info.command.as_deref().unwrap_or("verify");
        let summary = format!("Verify passed: {cmd}");
        dispatch_os_notification(
            &mut self.os_notify_cooldowns,
            &key,
            "Selt · Verify Passed",
            &summary,
            Some(terminal_id),
            self.prefs.notify_only_when_unfocused,
            self.window_focused,
        );
        self.toast_notice = Some(ToastNotice::new(
            terminal_id.to_string(),
            summary,
            ToastTone::Success,
            "Verify passed",
        ));
    }

    fn push_toast_inner(
        &mut self,
        tone: ToastTone,
        message: String,
        preview_handoff_id: Option<String>,
    ) {
        // Coalesce identical visible toasts so repeated triggers refresh instead of stacking.
        self.stacked_toasts.retain(|t| {
            !(t.tone == tone && t.message == message && t.preview_handoff_id == preview_handoff_id)
        });
        self.toast_seq = self.toast_seq.wrapping_add(1);
        self.stacked_toasts.push(StackedToast {
            id: self.toast_seq,
            tone,
            message,
            created_at: Instant::now(),
            preview_handoff_id,
        });
        while self.stacked_toasts.len() > MAX_STACKED_TOASTS {
            self.stacked_toasts.remove(0);
        }
    }

    pub(crate) fn push_toast(&mut self, tone: ToastTone, message: impl Into<String>) {
        self.push_toast_inner(tone, message.into(), None);
    }

    pub(crate) fn push_preview_handoff_toast(
        &mut self,
        preview_id: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.push_toast_inner(ToastTone::Warning, message.into(), Some(preview_id.into()));
    }

    pub(crate) fn push_info_toast(&mut self, message: impl Into<String>) {
        self.push_toast(ToastTone::Info, message);
    }

    pub(crate) fn push_success_toast(&mut self, message: impl Into<String>) {
        self.push_toast(ToastTone::Success, message);
    }

    pub(crate) fn dismiss_stacked_toast(&mut self, id: u64) {
        self.stacked_toasts.retain(|t| t.id != id);
    }

    pub(crate) fn expire_old_toasts(&mut self) -> bool {
        let now = Instant::now();
        let before = self.stacked_toasts.len();
        self.stacked_toasts
            .retain(|t| now.saturating_duration_since(t.created_at) < t.tone.auto_dismiss());
        let mut changed = self.stacked_toasts.len() != before;
        if let Some(notice) = &self.toast_notice
            && now.saturating_duration_since(notice.created_at) >= notice.tone.auto_dismiss()
        {
            self.toast_notice = None;
            changed = true;
        }
        changed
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
        if let Some(notice) = &self.toast_notice {
            let rem = notice
                .tone
                .auto_dismiss()
                .saturating_sub(now.saturating_duration_since(notice.created_at));
            min_remaining = Some(min_remaining.map_or(rem, |m| m.min(rem)));
        }
        min_remaining.map(|rem| {
            rem.saturating_add(Duration::from_millis(15))
                .max(Duration::from_millis(25))
        })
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
                self.activity_ui.expanded = Some(true);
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
        if self
            .toast_notice
            .as_ref()
            .is_some_and(|n| n.title == "Preview handoff" && n.terminal_id == preview_id)
        {
            self.toast_notice = None;
        }
        self.previews.sync_tab_visibility(true);
        let _ = self.sync_preview_pixels();
    }

    pub(crate) fn focus_first_pending_preview_handoff(&mut self) {
        let active_key = self.active_project_key();
        let pid = self
            .previews
            .any_pending_handoff_in_project(&active_key)
            .or_else(|| {
                self.previews
                    .sessions()
                    .iter()
                    .find(|s| s.state.handoff.is_some())
                    .map(|s| s.state.preview_id.clone())
            });
        if let Some(pid) = pid {
            self.focus_preview_handoff_by_id(&pid);
        } else {
            self.set_terminal_fullscreen(false);
            self.set_right_pane(RightPane::Preview);
            self.active_pane = ActivePane::Preview;
            self.previews.sync_tab_visibility(true);
        }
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
        self.toast_notice = None;
        self.sync_attention_and_notifications();
    }
}

fn toast_tone_visuals(tone: ToastTone, p: SeltPalette) -> (&'static Icon, Color, Color, Color) {
    match tone {
        // Quiet neutral mineral badge so informational notices stay distinct from amber warnings.
        ToastTone::Info => (&TOAST_INFO_ICON, p.text_dim, p.bg_hover, p.border),
        ToastTone::Success => (
            &TOAST_SUCCESS_ICON,
            p.green,
            p.green.alpha(0.13),
            p.green.alpha(0.28),
        ),
        ToastTone::Warning => (
            &TOAST_WARNING_ICON,
            p.yellow,
            p.yellow.alpha(0.14),
            p.yellow.alpha(0.30),
        ),
        ToastTone::Error => (
            &TOAST_ERROR_ICON,
            p.red,
            p.red.alpha(0.14),
            p.red.alpha(0.30),
        ),
    }
}

fn toast_card_style(card: El, width: f32, p: SeltPalette, is_light: bool) -> El {
    let (contact_alpha, ambient_alpha) = if is_light { (0.08, 0.14) } else { (0.28, 0.42) };
    card.w(width)
        .max_w(width)
        .min_w(0.0)
        .clip_x()
        .hit()
        .preserve_focus_on_press(true)
        .on_press(|_: &mut AppState| {})
        .radius(10.0)
        .continuous_corners()
        .fill(p.bg_raised)
        .border(1.0, p.border)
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

fn toast_icon_badge(tone: ToastTone, p: SeltPalette) -> El {
    let (ic, fg, bg, rim) = toast_tone_visuals(tone, p);
    el().size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .continuous_corners()
        .fill(bg)
        .border(1.0, rim)
        .child(icon(ic, 13.0).color(fg).a11y_hidden())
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
                .color(p.text_dim)
                .a11y_hidden(),
        )
}

pub(crate) fn notification_toast(
    notice: &ToastNotice,
    window_span: [f32; 2],
    theme: ThemeId,
    p: SeltPalette,
) -> El {
    let tid = notice.terminal_id.clone();
    let is_preview_handoff = notice.title == "Preview handoff";
    let width = (window_span[0] - 32.0).clamp(220.0, 340.0);
    let is_light = theme == ThemeId::Light;
    let tone = notice.tone;
    let title = notice.title;
    let body_style = TextStyle::new(12.5, 400.0).lh(17.5);
    let card_tid = tid.clone();

    let mut card = toast_card_style(
        row()
            .key("notification-toast")
            .role("status")
            .label(format!("{title} from {}", notice.terminal_id))
            .pin(None, Some(50.0), Some(16.0), None),
        width,
        p,
        is_light,
    );
    if is_preview_handoff {
        card = card
            .cursor(Cursor::Pointer)
            .on_press(move |s: &mut AppState| {
                s.focus_preview_handoff_by_id(&card_tid);
            });
    }
    card.px(12.0)
        .py(11.0)
        .items_start()
        .gap(10.0)
        .child(toast_icon_badge(tone, p).mt(1.0))
        .child(
            col()
                .grow(1.0)
                .shrink_by(1.0)
                .min_w(0.0)
                .gap(4.0)
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(6.0)
                        .child(
                            text(title)
                                .font(TextStyle::new(12.5, 600.0))
                                .color(p.text)
                                .shrink_by(0.0),
                        )
                        .child(
                            text(notice.terminal_id.clone())
                                .font(TextStyle::new(10.5, 500.0).mono())
                                .color(p.text_dim)
                                .grow(1.0)
                                .shrink_by(1.0)
                                .min_w(0.0)
                                .truncate(),
                        )
                        .child(toast_close_button(
                            "toast-dismiss",
                            "Dismiss notification",
                            p,
                            |s: &mut AppState| s.toast_notice = None,
                        )),
                )
                .child(
                    text(notice.summary.clone())
                        .key("toast-summary")
                        .font(body_style)
                        .color(p.text_dim)
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere()
                        .max_lines(3),
                )
                .child(
                    row().w_full().pt(4.0).justify_end().child(
                        el().key("toast-jump")
                            .role("button")
                            .label(if is_preview_handoff {
                                "Jump to preview"
                            } else {
                                "Jump to terminal"
                            })
                            .focusable(true)
                            .h(24.0)
                            .px(10.0)
                            .center()
                            .radius(6.0)
                            .continuous_corners()
                            .cursor(Cursor::Pointer)
                            .fill(p.bg_hover)
                            .hover(p.selection)
                            .border(1.0, p.border)
                            .on_press(move |s: &mut AppState, tx: &mut Tx| {
                                if is_preview_handoff {
                                    s.focus_preview_handoff_by_id(&tid);
                                    tx.focus("preview-canvas", false);
                                } else {
                                    s.focus_attention_terminal(&tid);
                                    s.focus_terminal_if_visible(tx);
                                }
                            })
                            .child(
                                text(if is_preview_handoff {
                                    "Open preview →"
                                } else {
                                    "Open terminal →"
                                })
                                .font(TextStyle::new(11.5, 500.0))
                                .color(p.text)
                                .a11y_hidden(),
                            ),
                    ),
                ),
        )
}

pub(crate) fn stacked_toasts_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.stacked_toasts.is_empty() {
        return None;
    }
    let width = (state.window_span[0] - 32.0).clamp(220.0, 340.0);
    let is_light = state.prefs.theme == ThemeId::Light;
    let body_style = TextStyle::new(12.5, 400.0).lh(17.5);
    let mut stack = col()
        .key("stacked-toasts")
        .w(width)
        .max_w(width)
        .gap(8.0)
        .pin(None, None, Some(16.0), Some(40.0));
    for toast in &state.stacked_toasts {
        let tid = toast.id;
        let is_handoff_toast = toast.preview_handoff_id.is_some();
        let mut card = toast_card_style(
            row().key(format!("stacked-toast-{tid}")).role("status"),
            width,
            p,
            is_light,
        );
        if is_handoff_toast {
            let handoff_preview_id = toast.preview_handoff_id.clone();
            card = card
                .cursor(Cursor::Pointer)
                .help("Click to open Web Preview tab awaiting handoff")
                .on_press(move |s: &mut AppState, tx: &mut Tx| {
                    if let Some(pid) = handoff_preview_id.as_deref() {
                        s.focus_preview_handoff_by_id(pid);
                    } else {
                        s.focus_first_pending_preview_handoff();
                    }
                    s.dismiss_stacked_toast(tid);
                    tx.focus("preview-canvas", false);
                });
        }
        stack = stack.child(
            card.px(12.0)
                .py(10.0)
                .items_start()
                .gap(10.0)
                .child(toast_icon_badge(toast.tone, p).mt(1.0))
                .child(
                    text(toast.message.clone())
                        .key(format!("stacked-toast-text-{tid}"))
                        .font(body_style)
                        .color(p.text)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere()
                        .max_lines(3),
                )
                .child(toast_close_button(
                    format!("stacked-toast-dismiss-{tid}"),
                    "Dismiss notification",
                    p,
                    move |s: &mut AppState| s.dismiss_stacked_toast(tid),
                )),
        );
    }
    Some(stack)
}
