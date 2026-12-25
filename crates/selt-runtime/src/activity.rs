//! Canonical `agent-activity` state reducer driven strictly by structured sidecar
//! events and explicit process exits — never inferred from raw PTY bytes.

use std::collections::BTreeMap;
use std::time::Instant;

use selt_shared::permissions::AgentPermissionMode;

use crate::sidecar::{SidecarEvent, SidecarEventKind};

const REPEATED_TOOL_FAILURE_THRESHOLD: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActivityStatus {
    #[default]
    Unknown,
    Idle,
    Working,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalActivity {
    pub terminal_id: String,
    pub status: ActivityStatus,
    pub idle_since: Option<Instant>,
    pub active_tool: Option<String>,
    pub blocked_reason: Option<String>,
    pub last_failure: Option<String>,
    pub last_interrupted: bool,
    pub pending_intervention_id: Option<String>,
    pub consecutive_tool_failures: u32,
    pub run_active: bool,
    pub model: Option<String>,
    pub thinking_level: Option<String>,
    pub usage: Option<String>,
    pub usage_totals: Option<selt_shared::usage::UsageTotals>,
    pub permission_mode: Option<AgentPermissionMode>,
}

impl TerminalActivity {
    fn new(terminal_id: &str) -> Self {
        Self {
            terminal_id: terminal_id.to_string(),
            status: ActivityStatus::Unknown,
            idle_since: None,
            active_tool: None,
            blocked_reason: None,
            last_failure: None,
            last_interrupted: false,
            pending_intervention_id: None,
            consecutive_tool_failures: 0,
            run_active: false,
            model: None,
            thinking_level: None,
            usage: None,
            usage_totals: None,
            permission_mode: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionItem {
    pub terminal_id: String,
    pub summary: String,
}

#[derive(Default)]
pub struct ActivityReducer {
    by_terminal: BTreeMap<String, TerminalActivity>,
}

impl ActivityReducer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn ensure_terminal(&mut self, terminal_id: &str) {
        self.by_terminal
            .entry(terminal_id.to_string())
            .or_insert_with(|| TerminalActivity::new(terminal_id));
    }

    pub fn remove_terminal(&mut self, terminal_id: &str) {
        self.by_terminal.remove(terminal_id);
    }

    pub fn clear_failure(&mut self, terminal_id: &str) {
        if let Some(entry) = self.by_terminal.get_mut(terminal_id) {
            entry.last_failure = None;
        }
    }

    pub fn mark_working_optimistic(&mut self, terminal_id: &str) {
        let entry = self
            .by_terminal
            .entry(terminal_id.to_string())
            .or_insert_with(|| TerminalActivity::new(terminal_id));
        entry.status = ActivityStatus::Working;
        entry.run_active = true;
        entry.idle_since = None;
        entry.blocked_reason = None;
        entry.pending_intervention_id = None;
        entry.last_interrupted = false;
    }

    pub fn mark_exiting(&mut self, terminal_id: &str) {
        let entry = self
            .by_terminal
            .entry(terminal_id.to_string())
            .or_insert_with(|| TerminalActivity::new(terminal_id));
        entry.status = ActivityStatus::Unknown;
        entry.run_active = false;
        entry.active_tool = None;
        entry.pending_intervention_id = None;
        entry.blocked_reason = None;
        entry.idle_since = None;
        entry.last_interrupted = false;
    }

    pub fn set_idle_since(&mut self, terminal_id: &str, when: Option<Instant>) {
        if let Some(entry) = self.by_terminal.get_mut(terminal_id) {
            entry.idle_since = when;
        }
    }

    pub fn apply_sidecar_event(&mut self, event: &SidecarEvent) {
        let entry = self
            .by_terminal
            .entry(event.terminal_id.clone())
            .or_insert_with(|| TerminalActivity::new(&event.terminal_id));

        match &event.kind {
            SidecarEventKind::AgentStart { run_id } => {
                let fresh_run = !entry.run_active || run_id.is_some();
                entry.status = ActivityStatus::Working;
                entry.idle_since = None;
                entry.run_active = true;
                entry.blocked_reason = None;
                entry.pending_intervention_id = None;
                entry.last_failure = None;
                entry.last_interrupted = false;
                if fresh_run {
                    entry.consecutive_tool_failures = 0;
                }
            }
            SidecarEventKind::ToolStart { name, .. } => {
                entry.status = ActivityStatus::Working;
                entry.idle_since = None;
                entry.blocked_reason = None;
                entry.pending_intervention_id = None;
                entry.active_tool = Some(name.clone());
            }
            SidecarEventKind::ToolEnd { ok: true, .. } => {
                entry.active_tool = None;
                entry.consecutive_tool_failures = 0;
            }
            SidecarEventKind::ToolEnd {
                ok: false, name, ..
            } => {
                entry.active_tool = None;
                entry.consecutive_tool_failures += 1;
                if entry.consecutive_tool_failures >= REPEATED_TOOL_FAILURE_THRESHOLD {
                    entry.status = ActivityStatus::Blocked;
                    entry.idle_since = None;
                    entry.blocked_reason = Some(format!("Repeated failures in {name}"));
                }
            }
            SidecarEventKind::AdmissionWait { reason }
            | SidecarEventKind::PermissionRequest { reason } => {
                entry.status = ActivityStatus::Blocked;
                entry.idle_since = None;
                entry.blocked_reason = Some(reason.clone());
            }
            SidecarEventKind::InterventionRequested { request_id, reason } => {
                entry.status = ActivityStatus::Blocked;
                entry.idle_since = None;
                entry.blocked_reason = Some(reason.clone());
                entry.pending_intervention_id = Some(request_id.clone());
            }
            SidecarEventKind::InterventionResolved { request_id } => {
                let matches = entry.pending_intervention_id.as_deref().is_some_and(|id| {
                    let generic_prefix = |s: &str| {
                        s.strip_suffix(":permission")
                            .or_else(|| s.strip_suffix(":question"))
                            .or_else(|| s.strip_suffix(":elicitation"))
                    };
                    id == request_id
                        || generic_prefix(id)
                            .is_some_and(|prefix| request_id.starts_with(&format!("{prefix}:")))
                        || generic_prefix(request_id)
                            .is_some_and(|prefix| id.starts_with(&format!("{prefix}:")))
                });
                if matches || request_id.is_empty() {
                    entry.pending_intervention_id = None;
                    entry.blocked_reason = None;
                    if entry.run_active {
                        entry.status = ActivityStatus::Working;
                        entry.idle_since = None;
                    } else {
                        entry.status = ActivityStatus::Idle;
                        if entry.idle_since.is_none() {
                            entry.idle_since = Some(Instant::now());
                        }
                    }
                }
            }
            SidecarEventKind::AgentSettled {
                outcome,
                critical_class,
            } => {
                entry.status = ActivityStatus::Idle;
                entry.idle_since = Some(Instant::now());
                entry.run_active = false;
                entry.active_tool = None;
                entry.blocked_reason = None;
                entry.pending_intervention_id = None;
                entry.consecutive_tool_failures = 0;
                entry.last_interrupted = outcome.as_deref() == Some("interrupted");
                entry.last_failure = if outcome.as_deref() == Some("failure") {
                    Some(
                        match critical_class
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(c) => format!("Run failed ({c})"),
                            None => "Agent run failed".to_string(),
                        },
                    )
                } else {
                    None
                };
            }
            SidecarEventKind::SessionReady { .. } => {
                entry.status = ActivityStatus::Idle;
                entry.idle_since = Some(Instant::now());
                entry.run_active = false;
                entry.active_tool = None;
                entry.blocked_reason = None;
                entry.last_failure = None;
                entry.last_interrupted = false;
                entry.pending_intervention_id = None;
                entry.consecutive_tool_failures = 0;
            }
            SidecarEventKind::AgentSettings {
                model,
                thinking_level,
                usage,
                usage_totals,
                permissions,
            } => {
                if model.is_some() {
                    entry.model = model.clone();
                }
                if thinking_level.is_some() {
                    entry.thinking_level = thinking_level.clone();
                }
                if usage.is_some() {
                    entry.usage = usage.clone();
                }
                if usage_totals.is_some() {
                    entry.usage_totals = *usage_totals;
                }
                if let Some(raw) = permissions.as_deref()
                    && let Some(mode) = AgentPermissionMode::parse(raw)
                {
                    entry.permission_mode = Some(mode);
                }
            }
            SidecarEventKind::SubagentSpawn { .. }
            | SidecarEventKind::SubagentCancel { .. }
            | SidecarEventKind::Plan { .. }
            | SidecarEventKind::SessionTitle { .. }
            | SidecarEventKind::Unknown(_) => {}
        }
    }

    pub fn on_process_exit(&mut self, terminal_id: &str, exit_code: Option<i32>) {
        let Some(entry) = self.by_terminal.get_mut(terminal_id) else {
            return;
        };
        entry.idle_since = None;
        if entry.run_active {
            entry.run_active = false;
            entry.active_tool = None;
            entry.status = ActivityStatus::Blocked;
            entry.blocked_reason = Some("Process exited during active run".to_string());
        } else if entry.status == ActivityStatus::Working {
            entry.active_tool = None;
            if exit_code.unwrap_or(0) == 0 {
                entry.status = ActivityStatus::Idle;
            } else {
                entry.status = ActivityStatus::Blocked;
                entry.blocked_reason = Some("Process exited during active tool".to_string());
            }
        }
    }

    pub fn status_for(&self, terminal_id: &str) -> ActivityStatus {
        self.by_terminal
            .get(terminal_id)
            .map(|a| a.status)
            .unwrap_or(ActivityStatus::Unknown)
    }

    pub fn activity_for(&self, terminal_id: &str) -> Option<&TerminalActivity> {
        self.by_terminal.get(terminal_id)
    }

    pub fn attention_items(&self) -> Vec<AttentionItem> {
        self.by_terminal
            .values()
            .filter(|a| a.status == ActivityStatus::Blocked)
            .map(|a| AttentionItem {
                terminal_id: a.terminal_id.clone(),
                summary: a
                    .blocked_reason
                    .clone()
                    .unwrap_or_else(|| "Agent blocked".to_string()),
            })
            .collect()
    }

    pub fn working_count(&self) -> usize {
        self.by_terminal
            .values()
            .filter(|a| a.status == ActivityStatus::Working)
            .count()
    }

    pub fn blocked_count(&self) -> usize {
        self.by_terminal
            .values()
            .filter(|a| a.status == ActivityStatus::Blocked)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(terminal_id: &str, kind: SidecarEventKind) -> SidecarEvent {
        SidecarEvent {
            terminal_id: terminal_id.to_string(),
            generation: 1,
            kind,
        }
    }

    #[test]
    fn activity_reducer_tracks_runs_repeated_failures_permissions_and_exit_during_run() {
        let mut r = ActivityReducer::new();
        r.ensure_terminal("term-1");
        assert_eq!(r.status_for("term-1"), ActivityStatus::Unknown);

        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);
        assert_eq!(r.working_count(), 1);

        for _ in 0..3 {
            r.apply_sidecar_event(&ev(
                "term-1",
                SidecarEventKind::ToolEnd {
                    name: "bash".to_string(),
                    ok: false,
                    path: None,
                },
            ));
        }
        assert_eq!(r.status_for("term-1"), ActivityStatus::Blocked);
        assert_eq!(r.blocked_count(), 1);
        assert_eq!(r.attention_items()[0].summary, "Repeated failures in bash");

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: None,
                critical_class: None,
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Idle);
        assert_eq!(r.blocked_count(), 0);

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::PermissionRequest {
                reason: "Run rm -rf".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Blocked);

        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionRequested {
                request_id: "req-9".to_string(),
                reason: "Approve bash".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Blocked);
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionResolved {
                request_id: "req-9".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);

        r.apply_sidecar_event(&ev("term-2", SidecarEventKind::AgentStart { run_id: None }));
        r.on_process_exit("term-2", Some(1));
        assert_eq!(r.status_for("term-2"), ActivityStatus::Blocked);
        assert_eq!(
            r.activity_for("term-2").unwrap().blocked_reason.as_deref(),
            Some("Process exited during active run")
        );

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettings {
                model: Some("openai/gpt-5.4".into()),
                thinking_level: Some("high".into()),
                usage: None,
                usage_totals: None,
                permissions: Some("always".into()),
            },
        ));
        assert_eq!(
            r.activity_for("term-1").unwrap().permission_mode,
            Some(AgentPermissionMode::Always)
        );
    }

    #[test]
    fn activity_reducer_records_and_clears_failed_agent_runs() {
        let mut r = ActivityReducer::new();
        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: Some("failure".into()),
                critical_class: Some("no-quiet-wins".into()),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Idle);
        assert_eq!(
            r.activity_for("term-1").unwrap().last_failure.as_deref(),
            Some("Run failed (no-quiet-wins)")
        );

        r.clear_failure("term-1");
        assert!(r.activity_for("term-1").unwrap().last_failure.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: Some("failure".into()),
                critical_class: None,
            },
        ));
        assert_eq!(
            r.activity_for("term-1").unwrap().last_failure.as_deref(),
            Some("Agent run failed")
        );
        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        assert!(r.activity_for("term-1").unwrap().last_failure.is_none());
    }

    #[test]
    fn on_process_exit_clears_working_status_from_tool_start_without_run_active() {
        let mut r = ActivityReducer::new();
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::ToolStart {
                name: "bash".to_string(),
                path: None,
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);
        assert_eq!(r.working_count(), 1);
        r.on_process_exit("term-1", Some(0));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Idle);
        assert_eq!(r.working_count(), 0);

        r.apply_sidecar_event(&ev(
            "term-2",
            SidecarEventKind::ToolStart {
                name: "edit".to_string(),
                path: None,
            },
        ));
        assert_eq!(r.working_count(), 1);
        r.on_process_exit("term-2", Some(1));
        assert_eq!(r.status_for("term-2"), ActivityStatus::Blocked);
        assert_eq!(
            r.activity_for("term-2").unwrap().blocked_reason.as_deref(),
            Some("Process exited during active tool")
        );
        assert_eq!(r.working_count(), 0);
    }

    #[test]
    fn tracks_idle_since_across_ready_working_blocked_settled_and_exit() {
        let mut r = ActivityReducer::new();
        r.ensure_terminal("term-1");
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::SessionReady { session_id: None },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Idle);
        assert!(r.activity_for("term-1").unwrap().idle_since.is_some());

        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: Some("success".into()),
                critical_class: None,
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Idle);
        assert!(r.activity_for("term-1").unwrap().idle_since.is_some());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::PermissionRequest {
                reason: "approve".into(),
            },
        ));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::SessionReady { session_id: None },
        ));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_some());
        r.mark_working_optimistic("term-1");
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);
        assert!(r.activity_for("term-1").unwrap().run_active);
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: Some("success".into()),
                critical_class: None,
            },
        ));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_some());
        r.mark_exiting("term-1");
        assert_eq!(r.status_for("term-1"), ActivityStatus::Unknown);
        assert!(!r.activity_for("term-1").unwrap().run_active);
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());

        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::SessionReady { session_id: None },
        ));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_some());
        r.on_process_exit("term-1", Some(0));
        assert!(r.activity_for("term-1").unwrap().idle_since.is_none());
    }

    #[test]
    fn resolves_generic_permission_interventions_and_tracks_interrupted_settles() {
        let mut r = ActivityReducer::new();
        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionRequested {
                request_id: "muse:permission".to_string(),
                reason: "Muse Code needs approval".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Blocked);
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionResolved {
                request_id: "muse:shell".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);
        assert!(
            r.activity_for("term-1")
                .unwrap()
                .pending_intervention_id
                .is_none()
        );

        // Reverse direction: tool-specific request cleared by generic `<cli>:permission`.
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionRequested {
                request_id: "claude:Bash".to_string(),
                reason: "Approve Bash".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Blocked);
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionResolved {
                request_id: "claude:permission".to_string(),
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);

        // AgentStart / ToolStart clears any stale pending_intervention_id.
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::InterventionRequested {
                request_id: "claude:permission".to_string(),
                reason: "Question".to_string(),
            },
        ));
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::ToolStart {
                name: "Read".to_string(),
                path: None,
            },
        ));
        assert_eq!(r.status_for("term-1"), ActivityStatus::Working);
        assert!(
            r.activity_for("term-1")
                .unwrap()
                .pending_intervention_id
                .is_none()
        );

        // Interrupted settle transitions to Idle with last_interrupted = true and no failure.
        r.apply_sidecar_event(&ev(
            "term-1",
            SidecarEventKind::AgentSettled {
                outcome: Some("interrupted".to_string()),
                critical_class: None,
            },
        ));
        let act = r.activity_for("term-1").unwrap();
        assert_eq!(act.status, ActivityStatus::Idle);
        assert!(act.last_interrupted);
        assert!(act.last_failure.is_none());

        // Starting a fresh turn clears last_interrupted.
        r.apply_sidecar_event(&ev("term-1", SidecarEventKind::AgentStart { run_id: None }));
        assert!(!r.activity_for("term-1").unwrap().last_interrupted);
    }
}
