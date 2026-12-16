//! Cross-project Attention aggregation, real per-project work counters, and
//! non-blocking native OS desktop notifications (`v0.1.80:electron/attention-notifier.ts`).

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use rune::tok::{TextStyle, radius, type_};
use rune::{El, col, el, row, text};
use selt_runtime::activity::ActivityStatus;
use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::verify::VerifyState;

use crate::app::{ActivePane, AppState, ToastNotice};
use crate::theme::SeltPalette;
use crate::unsaved::GENERAL_WORKSPACE_KEY;

const OS_NOTIFY_COOLDOWN: Duration = Duration::from_secs(15);
const TOAST_AUTO_DISMISS: Duration = Duration::from_secs(5);
const MAX_STACKED_TOASTS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToastTone {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub(crate) struct StackedToast {
    pub(crate) id: u64,
    pub(crate) tone: ToastTone,
    pub(crate) message: String,
    pub(crate) created_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AttentionKind {
    Blocked,
    VerifyFailed,
    PlanAttention,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AttentionEntry {
    pub(crate) kind: AttentionKind,
    pub(crate) key: String,
    pub(crate) project_key: String,
    pub(crate) project_name: String,
    pub(crate) terminal_id: String,
    pub(crate) title: String,
    pub(crate) summary: String,
}

/// Build the global cross-project Attention list covering blocked agents,
/// failed/timed-out Verify runs, and active/blocked Plan Board items.
pub(crate) fn collect_attention_entries(state: &AppState) -> Vec<AttentionEntry> {
    let mut entries = Vec::new();
    let project_name_for = |proj_key: &str| -> String {
        if proj_key == GENERAL_WORKSPACE_KEY || proj_key == "__default__" {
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
            .map(|t| t.project_key.clone())
            .unwrap_or_else(|| state.active_project_key())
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
            title: "Agent blocked".to_string(),
            summary: item.summary,
        });
    }

    // 2. Failed or timed-out Verify runs across all terminals.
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
            entries.push(AttentionEntry {
                kind: AttentionKind::VerifyFailed,
                key: format!("verify::{}::{:?}::{:?}", tab.id, info.state, info.run_id),
                project_name: project_name_for(&tab.project_key),
                project_key: tab.project_key.clone(),
                terminal_id: tab.id.clone(),
                title: label.to_string(),
                summary: format!("{cmd}{exit_note}"),
            });
        }
    }

    // 3. Stale or unverified Plan Board active tasks in active project.
    if let Some(proj) = state.workspace.active_project() {
        let active_tid = state
            .terminals
            .active_tab()
            .map(|t| t.id.clone())
            .unwrap_or_default();
        for (idx, task) in state.plan_board_ui.tasks.iter().enumerate() {
            if task.state == PlanTaskState::Active
                && !active_tid.is_empty()
                && matches!(
                    state.verify.info_for(&active_tid).state,
                    VerifyState::Fail | VerifyState::Timeout
                )
            {
                entries.push(AttentionEntry {
                    kind: AttentionKind::PlanAttention,
                    key: format!("plan::{}::{idx}", proj.storage_key),
                    project_key: proj.storage_key.clone(),
                    project_name: proj.name.clone(),
                    terminal_id: active_tid.clone(),
                    title: format!("Plan task #{} needs attention", idx + 1),
                    summary: task.text.clone(),
                });
            }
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
    let mut working = 0usize;
    for tab in &state.terminals.tabs {
        if tab.project_key == project_key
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
        .filter(|e| e.project_key == project_key)
        .count();
    (working, attention)
}

pub(crate) fn dispatch_os_notification(
    cooldowns: &mut HashMap<String, Instant>,
    dedup_key: &str,
    title: &str,
    body: &str,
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
    let title = title.to_string();
    let body = body.to_string();
    std::thread::spawn(move || {
        send_native_notification(&title, &body);
    });
}

#[cfg(target_os = "macos")]
fn send_native_notification(title: &str, body: &str) {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display notification \"{}\" with title \"{}\"",
        esc(body),
        esc(title)
    );
    let _ = std::process::Command::new("osascript")
        .args(["-e", &script])
        .status();
}

#[cfg(not(target_os = "macos"))]
fn send_native_notification(title: &str, body: &str) {
    let _ = std::process::Command::new("notify-send")
        .args([title, body])
        .status();
}

impl AppState {
    /// True when the user is currently viewing and focused on `terminal_id`.
    pub(crate) fn is_terminal_focused(&self, terminal_id: &str) -> bool {
        self.window_focused
            && self.show_terminal
            && !self.settings_open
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
                let allow = match entry.kind {
                    AttentionKind::Blocked => self.prefs.notify_on_blocked,
                    AttentionKind::VerifyFailed => self.prefs.notify_on_verify,
                    AttentionKind::PlanAttention => self.prefs.notify_on_task_done,
                };
                if allow && !self.is_terminal_focused(&entry.terminal_id) {
                    newest_toast = Some(ToastNotice {
                        terminal_id: entry.terminal_id.clone(),
                        summary: format!("{}: {}", entry.title, entry.summary),
                    });
                    dispatch_os_notification(
                        &mut self.os_notify_cooldowns,
                        &entry.key,
                        &format!("Selt · {}", entry.project_name),
                        &format!("{}: {}", entry.title, entry.summary),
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
        for tab in &self.terminals.tabs {
            if let Some(act) = self.terminals.activity.activity_for(&tab.id) {
                if act.status == ActivityStatus::Working {
                    currently_working.insert(tab.id.clone());
                } else if act.status == ActivityStatus::Idle
                    && self.previously_working_terminals.contains(&tab.id)
                    && self.prefs.notify_on_task_done
                    && active_focused_id.as_deref() != Some(tab.id.as_str())
                {
                    let key = format!("done::{}", tab.id);
                    let summary = format!("{} finished its turn", tab.title);
                    newest_toast = Some(ToastNotice {
                        terminal_id: tab.id.clone(),
                        summary: summary.clone(),
                    });
                    dispatch_os_notification(
                        &mut self.os_notify_cooldowns,
                        &key,
                        "Selt · Task Done",
                        &summary,
                        self.prefs.notify_only_when_unfocused,
                        self.window_focused,
                    );
                }
            }
        }
        self.previously_working_terminals = currently_working;

        if let Some(notice) = newest_toast {
            self.toast_notice = Some(notice);
        } else if let Some(cur) = &self.toast_notice {
            if self.is_terminal_focused(&cur.terminal_id) {
                self.toast_notice = None;
            } else if !entries
                .iter()
                .any(|e| e.terminal_id == cur.terminal_id && cur.summary.contains(&e.summary))
                && !cur.summary.ends_with("finished its turn")
            {
                // Keep task-done toasts until dismissed; clear resolved blocked/verify toasts.
                self.toast_notice = None;
            }
        }
    }

    pub(crate) fn notify_verify_finished(&mut self, terminal_id: &str) {
        if !self.prefs.notify_on_verify || self.is_terminal_focused(terminal_id) {
            return;
        }
        let info = self.verify.info_for(terminal_id);
        if info.state == VerifyState::Pass {
            let cmd = info.command.as_deref().unwrap_or("verify");
            let summary = format!("Verify passed: {cmd}");
            let key = format!("verify-pass::{terminal_id}::{:?}", info.run_id);
            dispatch_os_notification(
                &mut self.os_notify_cooldowns,
                &key,
                "Selt · Verify Passed",
                &summary,
                self.prefs.notify_only_when_unfocused,
                self.window_focused,
            );
            self.toast_notice = Some(ToastNotice {
                terminal_id: terminal_id.to_string(),
                summary,
            });
        }
    }

    pub(crate) fn push_toast(&mut self, tone: ToastTone, message: impl Into<String>) {
        self.toast_seq = self.toast_seq.wrapping_add(1);
        self.stacked_toasts.push(StackedToast {
            id: self.toast_seq,
            tone,
            message: message.into(),
            created_at: Instant::now(),
        });
        while self.stacked_toasts.len() > MAX_STACKED_TOASTS {
            self.stacked_toasts.remove(0);
        }
    }

    pub(crate) fn push_info_toast(&mut self, message: impl Into<String>) {
        self.push_toast(ToastTone::Info, message);
    }

    pub(crate) fn dismiss_stacked_toast(&mut self, id: u64) {
        self.stacked_toasts.retain(|t| t.id != id);
    }

    pub(crate) fn expire_old_toasts(&mut self) -> bool {
        let before = self.stacked_toasts.len();
        let now = Instant::now();
        self.stacked_toasts
            .retain(|t| now.duration_since(t.created_at) < TOAST_AUTO_DISMISS);
        self.stacked_toasts.len() != before
    }

    pub(crate) fn focus_attention_terminal(&mut self, terminal_id: &str) {
        if let Some(proj_key) = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .map(|t| t.project_key.clone())
        {
            if let Some(idx) = self
                .workspace
                .projects()
                .iter()
                .position(|p| p.storage_key == proj_key)
            {
                self.workspace.set_active(idx);
                self.swap_editor_for_active_project();
                self.expanded_dirs.clear();
                self.refresh_active_branch();
                self.refresh_tree();
                self.terminals.set_active_project(proj_key);
            } else if proj_key == GENERAL_WORKSPACE_KEY {
                self.select_general_workspace();
            }
        }
        self.terminals.activate_by_id(terminal_id);
        self.terminal_fullscreen = false;
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.attention_open = false;
        self.toast_notice = None;
    }
}

pub(crate) fn stacked_toasts_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    if state.stacked_toasts.is_empty() {
        return None;
    }
    let mut stack = col().key("stacked-toasts").w(320.0).gap(6.0);
    for toast in &state.stacked_toasts {
        let tid = toast.id;
        let tint = match toast.tone {
            ToastTone::Info => p.accent,
            ToastTone::Warning => p.yellow,
            ToastTone::Error => p.red,
        };
        stack = stack.child(
            row()
                .key(format!("stacked-toast-{tid}"))
                .w_full()
                .px(10.0)
                .py(8.0)
                .center_y()
                .justify_between()
                .gap(8.0)
                .radius(radius::MD)
                .fill(p.bg_panel)
                .border(1.0, tint.alpha(0.65))
                .child(
                    text(toast.message.clone())
                        .font(type_::BODY)
                        .color(p.text)
                        .grow(1.0)
                        .min_w(0.0),
                )
                .child(
                    el().key(format!("stacked-toast-dismiss-{tid}"))
                        .role("button")
                        .label("Dismiss notification")
                        .focusable(true)
                        .size(18.0, 18.0)
                        .center()
                        .radius(4.0)
                        .hover(p.bg_hover)
                        .on_press(move |s: &mut AppState| s.dismiss_stacked_toast(tid))
                        .child(
                            text("×")
                                .font(TextStyle::new(12.0, 600.0))
                                .color(p.text_dim)
                                .a11y_hidden(),
                        ),
                ),
        );
    }
    let top = (state.window_span[1] - 42.0 - state.stacked_toasts.len() as f32 * 44.0).max(56.0);
    let left = (state.window_span[0] - 336.0).max(16.0);
    Some(stack.absolute(left, top))
}
