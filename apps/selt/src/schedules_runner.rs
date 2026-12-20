//! Host execution, polling, notifications, and CLI IPC for persistent Scheduled Tasks.

use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use selt_runtime::cli_server::CliControlResponse;
use selt_runtime::scheduler::{
    NewScheduledTask, ScheduledTask, ScheduledTaskStore, TaskSchedule, add_days, epoch_ms_to_local,
    format_relative_time, format_task_schedule, local_to_epoch_ms, parse_hm,
    parse_interval_minutes, parse_local_datetime, parse_weekdays,
};
use serde_json::{Value, json};

use crate::app::{AppState, RightPane, ToastNotice};
use crate::notifications::{ToastTone, dispatch_os_notification};
use crate::terminal_chooser::CoreAgentHandoffOpts;

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub(crate) fn validate_schedule_model(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Model cannot be empty".into());
    }
    if trimmed.len() > 160 || trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err("Model override must not contain whitespace or control characters".into());
    }
    if let Some((prov, model)) = trimmed.split_once('/') {
        if prov.is_empty() || model.is_empty() {
            return Err("Model override must be 'provider/model' or a bare model id".into());
        }
        if selt_agent::providers::ProviderId::from_id(prov).is_none() {
            return Err(format!(
                "Unknown provider '{prov}' in model override '{trimmed}'"
            ));
        }
    }
    Ok(trimmed.to_string())
}

fn validate_schedule_effort(raw: &str) -> Result<String, String> {
    let lower = raw.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
    ) {
        Ok(lower)
    } else {
        Err(format!(
            "Invalid effort '{raw}'; expected off, minimal, low, medium, high, xhigh, or max"
        ))
    }
}

fn split_provider_model(raw: Option<&str>) -> (Option<String>, Option<String>) {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return (None, None);
    };
    if let Some((prov, model)) = s.split_once('/') {
        let prov = prov.trim();
        let model = model.trim();
        if !prov.is_empty() && !model.is_empty() {
            return (Some(prov.to_string()), Some(model.to_string()));
        }
    }
    (None, Some(s.to_string()))
}

fn task_to_json(task: &ScheduledTask, now_ms: u64) -> Value {
    json!({
        "id": task.id,
        "title": task.title,
        "prompt": task.prompt,
        "projectKey": task.project_key,
        "cwd": task.cwd,
        "schedule": task.schedule,
        "scheduleLabel": format_task_schedule(&task.schedule),
        "model": task.model,
        "effort": task.effort,
        "enabled": task.enabled,
        "completed": task.completed,
        "runCount": task.run_count,
        "nextRunAtMs": task.next_run_at_ms,
        "nextRunLocal": task.next_run_at_ms.map(|ms| epoch_ms_to_local(ms).format_datetime()),
        "nextRunIn": task.next_run_at_ms.map(|ms| format_relative_time(ms, now_ms)),
        "lastRunAtMs": task.last_run_at_ms,
        "lastRunTerminalId": task.last_run_terminal_id,
        "missedAtMs": task.missed_at_ms,
    })
}

fn parse_cli_schedule(cmd: &Value, now_ms: u64) -> Result<TaskSchedule, String> {
    let kind = cmd
        .get("kind")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .ok_or_else(|| "schedule kind is required (once, interval, daily, weekly)".to_string())?;
    match kind.as_str() {
        "once" | "at" | "on" => {
            if let Some(in_mins) = cmd
                .get("inMinutes")
                .or_else(|| cmd.get("in_minutes"))
                .and_then(Value::as_u64)
            {
                if !(1..=525_600).contains(&in_mins) {
                    return Err("inMinutes must be between 1 and 525600".into());
                }
                let run_at_ms = now_ms.saturating_add(in_mins.saturating_mul(60_000));
                let display_local = epoch_ms_to_local(run_at_ms).format_datetime();
                return Ok(TaskSchedule::Once {
                    run_at_ms,
                    display_local,
                });
            }
            if let Some(raw_dt) = cmd
                .get("runAt")
                .or_else(|| cmd.get("run_at"))
                .and_then(Value::as_str)
            {
                let trimmed = raw_dt.trim();
                if let Some((ms, display)) = parse_local_datetime(trimmed) {
                    return Ok(TaskSchedule::Once {
                        run_at_ms: ms,
                        display_local: display,
                    });
                }
                // Allow bare HH:MM -> today if still in future, else tomorrow (or +2d on DST gap).
                if let Some((h, m)) = parse_hm(trimmed) {
                    let local = epoch_ms_to_local(now_ms);
                    for offset in 0..=2u32 {
                        let (y, mo, d) = add_days(local.year, local.month, local.day, offset);
                        if let Some(cand) = local_to_epoch_ms(y, mo, d, h, m)
                            && cand > now_ms
                        {
                            return Ok(TaskSchedule::Once {
                                run_at_ms: cand,
                                display_local: epoch_ms_to_local(cand).format_datetime(),
                            });
                        }
                    }
                }
                return Err(format!(
                    "Invalid runAt '{trimmed}': expected 'YYYY-MM-DD HH:MM' or 'HH:MM'"
                ));
            }
            if let Some(ms) = cmd
                .get("runAtMs")
                .or_else(|| cmd.get("run_at_ms"))
                .and_then(Value::as_u64)
            {
                let display_local = epoch_ms_to_local(ms).format_datetime();
                return Ok(TaskSchedule::Once {
                    run_at_ms: ms,
                    display_local,
                });
            }
            Err("once schedule requires runAt ('YYYY-MM-DD HH:MM') or inMinutes".into())
        }
        "interval" | "every" => {
            let mins = if let Some(m) = cmd
                .get("everyMinutes")
                .or_else(|| cmd.get("every_minutes"))
                .and_then(Value::as_u64)
            {
                Some(m)
            } else if let Some(s) = cmd.get("interval").and_then(Value::as_str) {
                parse_interval_minutes(s)
            } else {
                None
            };
            let every_minutes = mins.ok_or_else(|| {
                "interval schedule requires everyMinutes (1..43200) or interval ('30m', '2h')"
                    .to_string()
            })?;
            Ok(TaskSchedule::Interval { every_minutes })
        }
        "daily" => {
            let (hour, minute) = parse_time_fields(cmd)?;
            Ok(TaskSchedule::Daily { hour, minute })
        }
        "weekly" => {
            let (hour, minute) = parse_time_fields(cmd)?;
            let weekdays = if let Some(arr) = cmd.get("weekdays").and_then(Value::as_array) {
                let mut out = Vec::new();
                for v in arr {
                    if let Some(n) = v.as_u64() {
                        if n <= 6 {
                            out.push(n as u8);
                        } else {
                            return Err(format!("Invalid weekday index {n}; expected 0..=6"));
                        }
                    } else if let Some(s) = v.as_str() {
                        let parsed = parse_weekdays(s)
                            .ok_or_else(|| format!("Invalid weekday '{s}' in weekdays array"))?;
                        out.extend(parsed);
                    } else {
                        return Err(format!("Invalid weekday entry {v} in weekdays array"));
                    }
                }
                out
            } else if let Some(s) = cmd.get("weekdays").and_then(Value::as_str) {
                parse_weekdays(s).ok_or_else(|| format!("Invalid weekdays '{s}'"))?
            } else {
                return Err(
                    "weekly schedule requires weekdays (e.g. 'mon,wed,fri' or [0,2,4])".into(),
                );
            };
            if weekdays.is_empty() {
                return Err("weekly schedule requires at least one weekday".into());
            }
            Ok(TaskSchedule::Weekly {
                weekdays,
                hour,
                minute,
            })
        }
        other => Err(format!(
            "Unsupported schedule kind '{other}'; expected once, interval, daily, or weekly"
        )),
    }
}

fn parse_time_fields(cmd: &Value) -> Result<(u8, u8), String> {
    if let Some(t) = cmd.get("time").and_then(Value::as_str) {
        return parse_hm(t).ok_or_else(|| format!("Invalid time '{t}': expected HH:MM (24h)"));
    }
    let hour = cmd
        .get("hour")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .ok_or_else(|| "time ('HH:MM') or hour/minute is required".to_string())?;
    let minute = cmd
        .get("minute")
        .and_then(Value::as_u64)
        .and_then(|v| u8::try_from(v).ok())
        .unwrap_or(0);
    if hour > 23 || minute > 59 {
        return Err("hour must be 0..23 and minute must be 0..59".into());
    }
    Ok((hour, minute))
}

impl AppState {
    pub(crate) fn init_scheduled_tasks_store(&mut self, data_dir: &std::path::Path) {
        let mut store = ScheduledTaskStore::load(data_dir.join("schedules.json"));
        if let Some(err) = &store.load_error {
            self.push_toast(
                ToastTone::Error,
                format!("Scheduled tasks file could not be loaded (saves paused to avoid data loss): {err}"),
            );
        }
        let now = now_epoch_ms();
        let missed = store.detect_missed_on_startup(now);
        if !missed.is_empty() {
            if let Err(err) = store.save() {
                self.push_toast(ToastTone::Error, err);
            }
            self.push_toast(
                ToastTone::Warning,
                format!(
                    "{} scheduled task(s) missed while Selt was closed — open Scheduled Tasks to run or dismiss",
                    missed.len()
                ),
            );
        }
        for task in store.tasks() {
            if let Some(missed_at) = task.missed_at_ms {
                self.seen_attention_keys
                    .insert(format!("missed-schedule::{}::{missed_at}", task.id));
            }
        }
        self.schedules_ui.store = store;
    }

    /// Poll persistent scheduled tasks on a lightweight 1-second cadence (cheap in-memory check).
    pub(crate) fn poll_scheduled_tasks(&mut self) -> bool {
        let due_poll = self
            .schedules_ui
            .last_poll
            .is_none_or(|t| t.elapsed() >= Duration::from_millis(1_000));
        if !due_poll {
            return false;
        }
        self.schedules_ui.last_poll = Some(Instant::now());
        let now = now_epoch_ms();
        let mut changed = false;
        let cur_minute = now / 60_000;
        if self.right_pane == RightPane::Schedules
            && cur_minute != self.schedules_ui.last_clock_minute
        {
            self.schedules_ui.last_clock_minute = cur_minute;
            changed = true;
        }
        if self.schedules_ui.store.has_pending_next_run() && self.poll_scheduled_tasks_at(now) > 0 {
            changed = true;
        }
        changed
    }

    /// Compute the exact idle delay until the next scheduled task or open clock minute ticks,
    /// avoiding unconditional 5-second idle wakeups when nothing is due soon.
    pub(crate) fn next_schedule_wake_delay(&self) -> Option<Duration> {
        let now = now_epoch_ms();
        let mut min_ms: Option<u64> = None;

        if self.right_pane == RightPane::Schedules {
            let until_next_min = 60_000u64.saturating_sub(now % 60_000).max(250);
            min_ms = Some(min_ms.map_or(until_next_min, |m| m.min(until_next_min)));
        }

        if self.schedules_ui.store.global_enabled {
            for task in self.schedules_ui.store.tasks() {
                if task.enabled
                    && !task.completed
                    && let Some(next_at) = task.next_run_at_ms
                {
                    // Cap sleep at 60s so sleep/wake clock jumps are caught promptly.
                    let wait = next_at.saturating_sub(now).clamp(250, 60_000);
                    min_ms = Some(min_ms.map_or(wait, |m| m.min(wait)));
                }
            }
        }

        if self.plan_board_ui.scheduler.enabled
            && self.plan_board_ui.scheduler.scheduled_count() > 0
        {
            let plan_tick = selt_runtime::plan_board::SCHEDULE_TICK_MS.max(250);
            min_ms = Some(min_ms.map_or(plan_tick, |m| m.min(plan_tick)));
        }

        min_ms.map(Duration::from_millis)
    }

    pub(crate) fn poll_scheduled_tasks_at(&mut self, now_ms: u64) -> usize {
        let prev_missed = self.schedules_ui.store.missed_count();
        let due = self.schedules_ui.store.poll_due(now_ms);
        let newly_missed = self
            .schedules_ui
            .store
            .missed_count()
            .saturating_sub(prev_missed);
        if newly_missed > 0 {
            self.push_toast(
                ToastTone::Warning,
                format!(
                    "{newly_missed} scheduled task(s) missed while system was asleep — open Scheduled Tasks to run or dismiss"
                ),
            );
        }
        if due.is_empty() {
            if newly_missed > 0 {
                if let Err(err) = self.schedules_ui.store.save() {
                    self.push_toast(ToastTone::Error, err);
                }
                return newly_missed;
            }
            return 0;
        }
        let mut launched = 0usize;
        for task in due {
            match self.launch_scheduled_task_tab(&task, false) {
                Ok(term_id) => {
                    self.schedules_ui
                        .store
                        .set_last_run_terminal_id(&task.id, term_id.clone());
                    let summary = format!("Scheduled task started: {}", task.title);
                    self.toast_notice = Some(ToastNotice::new(
                        term_id.clone(),
                        summary.clone(),
                        ToastTone::Info,
                        "Scheduled task",
                    ));
                    self.dispatch_sound_alert(selt_shared::preferences::SoundEvent::Scheduled);
                    dispatch_os_notification(
                        &mut self.os_notify_cooldowns,
                        &format!("sched-start::{}::{}", task.id, now_ms / 60_000),
                        "Selt · Scheduled Task",
                        &summary,
                        Some(&term_id),
                        self.prefs.notify_only_when_unfocused,
                        self.window_focused,
                    );
                    launched += 1;
                }
                Err(err) => {
                    self.schedules_ui.store.revert_failed_run(&task.id);
                    self.dispatch_sound_alert(selt_shared::preferences::SoundEvent::RunFailed);
                    self.push_toast(
                        ToastTone::Error,
                        format!("Scheduled task '{}' failed to launch: {err}", task.title),
                    );
                }
            }
        }
        if let Err(err) = self.schedules_ui.store.save() {
            self.push_toast(ToastTone::Error, err);
        }
        launched + newly_missed
    }

    /// Manually trigger a scheduled task immediately (`Run now`).
    pub(crate) fn run_scheduled_task_now(
        &mut self,
        id: &str,
        focus: bool,
    ) -> Result<String, String> {
        let Some(task) = self.schedules_ui.store.get(id).cloned() else {
            return Err(format!("Scheduled task '{id}' not found"));
        };
        let now = now_epoch_ms();
        let term_id = self.launch_scheduled_task_tab(&task, focus)?;
        let advance_schedule =
            task.missed_at_ms.is_some() || task.next_run_at_ms.is_some_and(|n| n <= now);
        self.schedules_ui
            .store
            .record_run(id, now, Some(term_id.clone()), advance_schedule);
        if let Err(err) = self.schedules_ui.store.save() {
            self.push_toast(ToastTone::Error, err);
        }
        let summary = format!("Scheduled task started: {}", task.title);
        if !focus {
            self.toast_notice = Some(ToastNotice::new(
                term_id.clone(),
                summary,
                ToastTone::Info,
                "Scheduled task",
            ));
        } else {
            self.push_toast(ToastTone::Info, summary);
        }
        Ok(term_id)
    }

    fn launch_scheduled_task_tab(
        &mut self,
        task: &ScheduledTask,
        focus: bool,
    ) -> Result<String, String> {
        let cwd = PathBuf::from(&task.cwd);
        let cwd_resolved = if cwd.is_dir() {
            cwd
        } else {
            self.workspace
                .projects()
                .iter()
                .find(|p| p.storage_key == task.project_key)
                .map(|p| p.root.clone())
                .unwrap_or_else(|| self.default_terminal_cwd())
        };
        let (provider_override, model_override) = split_provider_model(task.model.as_deref());
        let title = format!("⏰ {}", task.title);
        let (term_id, _session_id) = self.spawn_core_agent_handoff(CoreAgentHandoffOpts {
            cwd_override: Some(cwd_resolved),
            project_key_override: Some(task.project_key.clone()),
            source_terminal_id: None,
            source_session_id: None,
            notify_parent: false,
            provider_override,
            model_override,
            effort_override: task.effort.clone(),
            use_delegated_defaults: false,
            initial_prompt: task.prompt.clone(),
            title_override: Some(title),
            focus,
        })?;
        if focus && task.project_key == self.active_project_key() {
            self.pending_focus_terminal = true;
        }
        Ok(term_id)
    }

    pub(crate) fn handle_cli_schedule_command(&mut self, cmd: &Value) -> CliControlResponse {
        let action = cmd
            .get("action")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_else(|| "list".to_string());
        let now = now_epoch_ms();
        let source_tid = cmd
            .get("terminalId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cwd_from_cmd = cmd
            .get("cwd")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .filter(|p| p.is_dir());
        let project_key = source_tid
            .and_then(|tid| {
                self.terminals
                    .tabs
                    .iter()
                    .find(|t| t.id == tid)
                    .map(|t| t.project_key.clone())
            })
            .or_else(|| {
                cwd_from_cmd.as_ref().and_then(|c| {
                    self.workspace
                        .projects()
                        .iter()
                        .find(|p| c.starts_with(&p.root))
                        .map(|p| p.storage_key.clone())
                })
            })
            .unwrap_or_else(|| self.active_project_key());
        let cwd = cwd_from_cmd
            .or_else(|| {
                self.workspace
                    .projects()
                    .iter()
                    .find(|p| p.storage_key == project_key)
                    .map(|p| p.root.clone())
            })
            .unwrap_or_else(|| self.default_terminal_cwd());

        match action.as_str() {
            "list" => {
                let all = cmd.get("all").and_then(Value::as_bool).unwrap_or(false);
                let items: Vec<Value> = self
                    .schedules_ui
                    .store
                    .tasks()
                    .iter()
                    .filter(|t| all || t.project_key == project_key)
                    .map(|t| task_to_json(t, now))
                    .collect();
                let count = items.len();
                CliControlResponse::ok_msg(
                    format!("{count} scheduled task(s)"),
                    Some(json!({
                        "localNow": epoch_ms_to_local(now).format_datetime(),
                        "globalEnabled": self.schedules_ui.store.global_enabled,
                        "projectKey": project_key,
                        "tasks": items,
                    })),
                )
            }
            "create" => {
                let prompt = cmd
                    .get("prompt")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let title = cmd
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let schedule = match parse_cli_schedule(cmd, now) {
                    Ok(s) => s,
                    Err(e) => return CliControlResponse::err(e),
                };
                let model = match cmd
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => match validate_schedule_model(raw) {
                        Ok(valid) => Some(valid),
                        Err(e) => return CliControlResponse::err(e),
                    },
                    None => None,
                };
                let effort = match cmd
                    .get("effort")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(raw) => match validate_schedule_effort(raw) {
                        Ok(valid) => Some(valid),
                        Err(e) => return CliControlResponse::err(e),
                    },
                    None => None,
                };
                match self.schedules_ui.store.create(
                    NewScheduledTask {
                        title,
                        prompt,
                        project_key,
                        cwd: cwd.to_string_lossy().to_string(),
                        schedule,
                        model,
                        effort,
                    },
                    now,
                ) {
                    Ok(task) => {
                        if let Err(err) = self.schedules_ui.store.save() {
                            let _ = self.schedules_ui.store.delete(&task.id);
                            return CliControlResponse::err(err);
                        }
                        self.push_toast(
                            ToastTone::Info,
                            format!(
                                "Scheduled '{}': {}",
                                task.title,
                                format_task_schedule(&task.schedule)
                            ),
                        );
                        CliControlResponse::ok_msg(
                            format!(
                                "Scheduled '{}' ({}) — {}",
                                task.title,
                                task.id,
                                format_task_schedule(&task.schedule)
                            ),
                            Some(task_to_json(&task, now)),
                        )
                    }
                    Err(e) => CliControlResponse::err(e),
                }
            }
            "pause" | "resume" => {
                let Some(id) = cmd.get("id").and_then(Value::as_str).map(str::trim) else {
                    return CliControlResponse::err("id is required");
                };
                let enable = action == "resume";
                match self.schedules_ui.store.set_enabled(id, enable, now) {
                    Ok(task) => {
                        if let Err(err) = self.schedules_ui.store.save() {
                            return CliControlResponse::err(err);
                        }
                        let verb = if enable { "Resumed" } else { "Paused" };
                        CliControlResponse::ok_msg(
                            format!("{verb} scheduled task '{}' ({})", task.title, task.id),
                            Some(task_to_json(&task, now)),
                        )
                    }
                    Err(e) => CliControlResponse::err(e),
                }
            }
            "delete" | "remove" => {
                let Some(id) = cmd.get("id").and_then(Value::as_str).map(str::trim) else {
                    return CliControlResponse::err("id is required");
                };
                match self.schedules_ui.store.delete(id) {
                    Ok(task) => {
                        if let Err(err) = self.schedules_ui.store.save() {
                            return CliControlResponse::err(err);
                        }
                        CliControlResponse::ok_msg(
                            format!("Deleted scheduled task '{}' ({})", task.title, task.id),
                            Some(task_to_json(&task, now)),
                        )
                    }
                    Err(e) => CliControlResponse::err(e),
                }
            }
            "run_now" | "run" => {
                let Some(id) = cmd.get("id").and_then(Value::as_str).map(str::trim) else {
                    return CliControlResponse::err("id is required");
                };
                let focus = cmd.get("focus").and_then(Value::as_bool).unwrap_or(false);
                match self.run_scheduled_task_now(id, focus) {
                    Ok(term_id) => {
                        let data = self
                            .schedules_ui
                            .store
                            .get(id)
                            .map(|t| task_to_json(t, now));
                        CliControlResponse::ok_msg(
                            format!("Started scheduled task {id} in {term_id}"),
                            data,
                        )
                    }
                    Err(e) => CliControlResponse::err(e),
                }
            }
            "dismiss_missed" => {
                let Some(id) = cmd.get("id").and_then(Value::as_str).map(str::trim) else {
                    return CliControlResponse::err("id is required");
                };
                match self.schedules_ui.store.dismiss_missed(id) {
                    Ok(task) => {
                        if let Err(err) = self.schedules_ui.store.save() {
                            return CliControlResponse::err(err);
                        }
                        CliControlResponse::ok_msg(
                            format!("Dismissed missed notice for '{}'", task.title),
                            Some(task_to_json(&task, now)),
                        )
                    }
                    Err(e) => CliControlResponse::err(e),
                }
            }
            other => CliControlResponse::err(format!("Unknown schedule action '{other}'")),
        }
    }
}
