//! Background Plan Board task scheduler (`@every` / `@at`, `v0.1.80:electron/scheduler.ts`).
//!
//! Tracks scheduled tasks derived from `plan_board::parse_schedule_marker` without
//! blocking the UI thread or spawning OS timers; callers poll `poll_due(...)` on a
//! 60-second tick (or deterministic test clocks).

use std::collections::BTreeMap;

use crate::plan_board::{PlanTask, PlanTaskState, ScheduleSpec, parse_schedule_marker};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledEntry {
    pub task_text: String,
    pub spec: ScheduleSpec,
    pub last_fired_ms: Option<u64>,
    pub last_day_key: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduledFire {
    pub task_text: String,
    pub spec: ScheduleSpec,
}

#[derive(Debug, Default)]
pub struct ScheduleRunner {
    pub enabled: bool,
    entries: BTreeMap<String, ScheduledEntry>,
}

impl ScheduleRunner {
    pub fn new() -> Self {
        Self {
            enabled: true,
            entries: BTreeMap::new(),
        }
    }

    pub fn scheduled_count(&self) -> usize {
        self.entries.len()
    }

    pub fn entries(&self) -> Vec<&ScheduledEntry> {
        self.entries.values().collect()
    }

    /// Synchronize scheduled tasks from the active Plan Board while preserving
    /// `last_fired_ms` and `last_day_key` for unchanged task lines.
    pub fn sync_tasks(&mut self, tasks: &[PlanTask], now_ms: u64) {
        let mut next = BTreeMap::new();
        for task in tasks {
            if task.state == PlanTaskState::Done {
                continue;
            }
            let Some(spec) = parse_schedule_marker(&task.text) else {
                continue;
            };
            let existing = self.entries.get(&task.text);
            next.insert(
                task.text.clone(),
                ScheduledEntry {
                    task_text: task.text.clone(),
                    spec,
                    last_fired_ms: existing.and_then(|e| e.last_fired_ms).or(Some(now_ms)),
                    last_day_key: existing.and_then(|e| e.last_day_key),
                },
            );
        }
        self.entries = next;
    }

    /// Return all due tasks at `(now_ms, local_hour, local_minute, local_day_key)`
    /// and advance their firing timestamps so each trigger fires at most once per window.
    pub fn poll_due(
        &mut self,
        now_ms: u64,
        local_hour: u8,
        local_minute: u8,
        local_day_key: u32,
    ) -> Vec<ScheduledFire> {
        if !self.enabled {
            return Vec::new();
        }
        let mut due = Vec::new();
        for entry in self.entries.values_mut() {
            let fire = match entry.spec {
                ScheduleSpec::Every { interval_ms } => match entry.last_fired_ms {
                    Some(prev) => now_ms.saturating_sub(prev) >= interval_ms,
                    None => true,
                },
                ScheduleSpec::At { hour, minute } => {
                    hour == local_hour
                        && minute == local_minute
                        && entry.last_day_key != Some(local_day_key)
                }
            };
            if fire {
                entry.last_fired_ms = Some(now_ms);
                if matches!(entry.spec, ScheduleSpec::At { .. }) {
                    entry.last_day_key = Some(local_day_key);
                }
                due.push(ScheduledFire {
                    task_text: entry.task_text.clone(),
                    spec: entry.spec,
                });
            }
        }
        due
    }
}

/// Format a concise schedule pill label for UI cards.
pub fn format_schedule_badge(spec: ScheduleSpec) -> String {
    match spec {
        ScheduleSpec::Every { interval_ms } => {
            if interval_ms.is_multiple_of(86_400_000) {
                format!("@every {}d", interval_ms / 86_400_000)
            } else if interval_ms.is_multiple_of(3_600_000) {
                format!("@every {}h", interval_ms / 3_600_000)
            } else {
                format!("@every {}m", interval_ms / 60_000)
            }
        }
        ScheduleSpec::At { hour, minute } => format!("@at {hour:02}:{minute:02}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_board::parse_plan_tasks;

    #[test]
    fn scheduler_fires_every_and_at_tasks_without_double_firing() {
        let tasks = parse_plan_tasks(
            "## Plan\n- Run audit on `src/lib.rs` @every 10m\n- Daily check on `src/app.rs` @at 09:30\n- Too fast @every 1m\n",
            None,
        );
        let mut runner = ScheduleRunner::new();
        runner.sync_tasks(&tasks, 1_000);
        // `@every 1m` is below MIN_SCHEDULE_INTERVAL_MS (5m), so ignored.
        assert_eq!(runner.scheduled_count(), 2);

        // Before 10m elapsed and wrong time -> nothing due.
        assert!(runner.poll_due(1_000 + 60_000, 9, 29, 20261215).is_empty());

        // At 09:30 -> `@at` fires once for that day_key.
        let at_due = runner.poll_due(1_000 + 120_000, 9, 30, 20261215);
        assert_eq!(at_due.len(), 1);
        assert!(at_due[0].task_text.contains("@at 09:30"));
        assert!(runner.poll_due(1_000 + 125_000, 9, 30, 20261215).is_empty());

        // After 10m -> `@every 10m` fires once.
        let every_due = runner.poll_due(1_000 + 600_000, 9, 40, 20261215);
        assert_eq!(every_due.len(), 1);
        assert!(every_due[0].task_text.contains("@every 10m"));

        // Pausing suppresses firing.
        runner.enabled = false;
        assert!(
            runner
                .poll_due(1_000 + 2_000_000, 9, 30, 20261216)
                .is_empty()
        );
    }
}
