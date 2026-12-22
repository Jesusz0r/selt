//! Scheduled Tasks right-side panel: create, edit, pause/resume, run now, and delete
//! recurring or one-shot scheduled agent tasks. Zero FS I/O inside `view()`.

use std::time::Instant;

use rune::tok::{TextStyle, radius};
use rune::{Align, Color, Cursor, El, ScrollSpec, TextEdit, col, el, row, text, text_input};
use selt_runtime::scheduler::{
    NewScheduledTask, ScheduledTask, ScheduledTaskStore, ScheduledTaskUpdate, TaskSchedule,
    add_days, epoch_ms_to_local, format_relative_time, format_task_schedule, local_to_epoch_ms,
    parse_hm, parse_interval_minutes, parse_ymd, weekday_short_label,
};

use crate::app::{ActivePane, AppState, RightPane};
use crate::notifications::ToastTone;
use crate::review_panel::{
    ButtonStyle, action_pill, action_pill_sized, empty_card, hairline_container, panel_close_btn,
};
use crate::schedules_runner::{now_epoch_ms, validate_schedule_model};
use crate::theme::SeltPalette;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ScheduleFormKind {
    #[default]
    Once,
    Interval,
    Daily,
    Weekly,
}

impl ScheduleFormKind {
    fn label(self) -> &'static str {
        match self {
            Self::Once => "One-time",
            Self::Interval => "Every",
            Self::Daily => "Daily",
            Self::Weekly => "Weekly",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum ScheduleStatusFilter {
    #[default]
    All,
    Active,
    Missed,
    Paused,
}

pub(crate) struct SchedulesUiState {
    pub(crate) store: ScheduledTaskStore,
    pub(crate) show_all_projects: bool,
    pub(crate) status_filter: ScheduleStatusFilter,
    pub(crate) confirm_delete_id: Option<String>,
    pub(crate) form_open: bool,
    pub(crate) editing_id: Option<String>,
    pub(crate) kind: ScheduleFormKind,
    pub(crate) title_input: TextEdit,
    pub(crate) prompt_input: TextEdit,
    pub(crate) date_input: TextEdit,
    pub(crate) time_input: TextEdit,
    pub(crate) interval_input: TextEdit,
    pub(crate) weekdays: [bool; 7],
    pub(crate) model_input: TextEdit,
    pub(crate) form_error: Option<String>,
    pub(crate) last_poll: Option<Instant>,
    pub(crate) last_clock_minute: u64,
}

impl Default for SchedulesUiState {
    fn default() -> Self {
        let now = now_epoch_ms();
        let default_dt = epoch_ms_to_local(now.saturating_add(30 * 60_000));
        Self {
            store: ScheduledTaskStore::in_memory(),
            show_all_projects: false,
            status_filter: ScheduleStatusFilter::All,
            confirm_delete_id: None,
            form_open: false,
            editing_id: None,
            kind: ScheduleFormKind::Once,
            title_input: TextEdit::new(""),
            prompt_input: TextEdit::new(""),
            date_input: TextEdit::new(default_dt.format_date()),
            time_input: TextEdit::new(default_dt.format_time()),
            interval_input: TextEdit::new("30m"),
            weekdays: [true, true, true, true, true, false, false],
            model_input: TextEdit::new(""),
            form_error: None,
            last_poll: None,
            last_clock_minute: now / 60_000,
        }
    }
}

impl SchedulesUiState {
    pub(crate) fn blur_inputs(&mut self) {
        self.title_input.focused = false;
        self.prompt_input.focused = false;
        self.date_input.focused = false;
        self.time_input.focused = false;
        self.interval_input.focused = false;
        self.model_input.focused = false;
    }

    pub(crate) fn has_focused_input(&self, panel_open: bool) -> bool {
        panel_open
            && self.form_open
            && (self.title_input.focused
                || self.prompt_input.focused
                || self.date_input.focused
                || self.time_input.focused
                || self.interval_input.focused
                || self.model_input.focused)
    }

    fn reset_form_defaults(&mut self, now_ms: u64) {
        let dt = epoch_ms_to_local(now_ms.saturating_add(30 * 60_000));
        self.editing_id = None;
        self.kind = ScheduleFormKind::Once;
        self.title_input = TextEdit::new("");
        self.prompt_input = TextEdit::new("");
        self.date_input = TextEdit::new(dt.format_date());
        self.time_input = TextEdit::new(dt.format_time());
        self.interval_input = TextEdit::new("30m");
        self.weekdays = [true, true, true, true, true, false, false];
        self.model_input = TextEdit::new("");
        self.form_error = None;
    }

    fn load_task_into_form(&mut self, task: &ScheduledTask) {
        self.editing_id = Some(task.id.clone());
        self.title_input = TextEdit::new(&task.title);
        self.prompt_input = TextEdit::new(&task.prompt);
        self.model_input = TextEdit::new(task.model.as_deref().unwrap_or(""));
        self.form_error = None;
        match &task.schedule {
            TaskSchedule::Once { run_at_ms, .. } => {
                self.kind = ScheduleFormKind::Once;
                let dt = epoch_ms_to_local(*run_at_ms);
                self.date_input = TextEdit::new(dt.format_date());
                self.time_input = TextEdit::new(dt.format_time());
            }
            TaskSchedule::Interval { every_minutes } => {
                self.kind = ScheduleFormKind::Interval;
                let label = if every_minutes.is_multiple_of(1440) {
                    format!("{}d", every_minutes / 1440)
                } else if every_minutes.is_multiple_of(60) {
                    format!("{}h", every_minutes / 60)
                } else {
                    format!("{every_minutes}m")
                };
                self.interval_input = TextEdit::new(label);
            }
            TaskSchedule::Daily { hour, minute } => {
                self.kind = ScheduleFormKind::Daily;
                self.time_input = TextEdit::new(format!("{hour:02}:{minute:02}"));
            }
            TaskSchedule::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                self.kind = ScheduleFormKind::Weekly;
                self.weekdays = [false; 7];
                for &d in weekdays {
                    if let Some(slot) = self.weekdays.get_mut(usize::from(d)) {
                        *slot = true;
                    }
                }
                self.time_input = TextEdit::new(format!("{hour:02}:{minute:02}"));
            }
        }
        self.form_open = true;
    }
}

impl AppState {
    pub(crate) fn open_schedules_panel(&mut self) {
        self.set_right_pane(RightPane::Schedules);
        if self.schedules_ui.store.tasks().is_empty() && !self.schedules_ui.form_open {
            self.schedules_ui.reset_form_defaults(now_epoch_ms());
            self.schedules_ui.form_open = true;
        }
        self.terminal_fullscreen = false;
        self.active_pane = ActivePane::Editor;
    }

    pub(crate) fn close_schedules_panel(&mut self) {
        self.close_right_pane_completely();
    }

    pub(crate) fn open_new_schedule_form(&mut self) {
        self.schedules_ui.reset_form_defaults(now_epoch_ms());
        self.schedules_ui.form_open = true;
    }

    pub(crate) fn edit_scheduled_task(&mut self, id: &str) {
        if let Some(task) = self.schedules_ui.store.get(id).cloned() {
            self.schedules_ui.load_task_into_form(&task);
        }
    }

    pub(crate) fn cancel_schedule_form(&mut self) {
        self.schedules_ui.blur_inputs();
        self.schedules_ui.form_open = false;
        self.schedules_ui.editing_id = None;
        self.schedules_ui.form_error = None;
    }

    pub(crate) fn apply_schedule_quick_preset(&mut self, preset: &str) {
        let now = now_epoch_ms();
        self.schedules_ui.form_error = None;
        match preset {
            "+15m" => {
                let dt = epoch_ms_to_local(now.saturating_add(15 * 60_000));
                self.schedules_ui.kind = ScheduleFormKind::Once;
                self.schedules_ui.date_input = TextEdit::new(dt.format_date());
                self.schedules_ui.time_input = TextEdit::new(dt.format_time());
            }
            "+1h" => {
                let dt = epoch_ms_to_local(now.saturating_add(60 * 60_000));
                self.schedules_ui.kind = ScheduleFormKind::Once;
                self.schedules_ui.date_input = TextEdit::new(dt.format_date());
                self.schedules_ui.time_input = TextEdit::new(dt.format_time());
            }
            "tomorrow-9am" => {
                let local = epoch_ms_to_local(now);
                let (y, m, d) = add_days(local.year, local.month, local.day, 1);
                self.schedules_ui.kind = ScheduleFormKind::Once;
                self.schedules_ui.date_input = TextEdit::new(format!("{y:04}-{m:02}-{d:02}"));
                self.schedules_ui.time_input = TextEdit::new("09:00");
            }
            "15m" | "30m" | "1h" | "6h" | "1d" => {
                self.schedules_ui.kind = ScheduleFormKind::Interval;
                self.schedules_ui.interval_input = TextEdit::new(preset);
            }
            "09:00" | "13:00" | "18:00" => {
                self.schedules_ui.time_input = TextEdit::new(preset);
            }
            "weekdays" => {
                self.schedules_ui.kind = ScheduleFormKind::Weekly;
                self.schedules_ui.weekdays = [true, true, true, true, true, false, false];
            }
            "weekends" => {
                self.schedules_ui.kind = ScheduleFormKind::Weekly;
                self.schedules_ui.weekdays = [false, false, false, false, false, true, true];
            }
            _ => {}
        }
    }

    pub(crate) fn submit_schedule_form(&mut self) {
        let now = now_epoch_ms();
        let schedule = match self.schedules_ui.kind {
            ScheduleFormKind::Once => {
                let Some((y, mo, d)) = parse_ymd(&self.schedules_ui.date_input.text) else {
                    self.schedules_ui.form_error =
                        Some("Enter a valid date as YYYY-MM-DD (e.g. 2026-12-20)".into());
                    return;
                };
                let Some((h, m)) = parse_hm(&self.schedules_ui.time_input.text) else {
                    self.schedules_ui.form_error =
                        Some("Enter a valid 24h time as HH:MM (e.g. 14:30)".into());
                    return;
                };
                let Some(run_at_ms) = local_to_epoch_ms(y, mo, d, h, m) else {
                    self.schedules_ui.form_error =
                        Some("Could not convert local date/time to timestamp".into());
                    return;
                };
                TaskSchedule::Once {
                    run_at_ms,
                    display_local: format!("{y:04}-{mo:02}-{d:02} {h:02}:{m:02}"),
                }
            }
            ScheduleFormKind::Interval => {
                let Some(every_minutes) =
                    parse_interval_minutes(&self.schedules_ui.interval_input.text)
                else {
                    self.schedules_ui.form_error =
                        Some("Enter an interval like 15m, 1h, 6h, or 1d".into());
                    return;
                };
                TaskSchedule::Interval { every_minutes }
            }
            ScheduleFormKind::Daily => {
                let Some((hour, minute)) = parse_hm(&self.schedules_ui.time_input.text) else {
                    self.schedules_ui.form_error =
                        Some("Enter a valid 24h time as HH:MM (e.g. 09:00)".into());
                    return;
                };
                TaskSchedule::Daily { hour, minute }
            }
            ScheduleFormKind::Weekly => {
                let weekdays: Vec<u8> = self
                    .schedules_ui
                    .weekdays
                    .iter()
                    .enumerate()
                    .filter_map(|(i, on)| on.then_some(i as u8))
                    .collect();
                if weekdays.is_empty() {
                    self.schedules_ui.form_error =
                        Some("Select at least one weekday (Mon-Sun)".into());
                    return;
                }
                let Some((hour, minute)) = parse_hm(&self.schedules_ui.time_input.text) else {
                    self.schedules_ui.form_error =
                        Some("Enter a valid 24h time as HH:MM (e.g. 09:00)".into());
                    return;
                };
                TaskSchedule::Weekly {
                    weekdays,
                    hour,
                    minute,
                }
            }
        };

        let title = self.schedules_ui.title_input.text.clone();
        let prompt = self.schedules_ui.prompt_input.text.clone();
        let model_raw = self.schedules_ui.model_input.text.trim();
        let model = if model_raw.is_empty() {
            None
        } else {
            match validate_schedule_model(model_raw) {
                Ok(valid) => Some(valid),
                Err(err) => {
                    self.schedules_ui.form_error = Some(err);
                    return;
                }
            }
        };

        let res = if let Some(edit_id) = self.schedules_ui.editing_id.clone() {
            let existing_effort = self
                .schedules_ui
                .store
                .get(&edit_id)
                .and_then(|t| t.effort.clone());
            self.schedules_ui.store.update(
                &edit_id,
                ScheduledTaskUpdate {
                    title,
                    prompt,
                    schedule,
                    model,
                    effort: existing_effort,
                },
                now,
            )
        } else {
            let project_key = self.active_project_key();
            let cwd = self.default_terminal_cwd().to_string_lossy().to_string();
            self.schedules_ui.store.create(
                NewScheduledTask {
                    title,
                    prompt,
                    project_key,
                    cwd,
                    schedule,
                    model,
                    effort: None,
                },
                now,
            )
        };

        match res {
            Ok(task) => {
                let verb = if self.schedules_ui.editing_id.is_some() {
                    "Updated"
                } else {
                    "Scheduled"
                };
                if let Err(err) = self.schedules_ui.store.save() {
                    self.push_toast(ToastTone::Error, err);
                }
                self.schedules_ui.blur_inputs();
                self.schedules_ui.form_open = false;
                self.schedules_ui.editing_id = None;
                self.schedules_ui.form_error = None;
                self.push_toast(
                    ToastTone::Info,
                    format!(
                        "{verb} '{}': {}",
                        task.title,
                        format_task_schedule(&task.schedule)
                    ),
                );
            }
            Err(err) => {
                self.schedules_ui.form_error = Some(err);
            }
        }
    }

    pub(crate) fn toggle_all_schedules_enabled(&mut self) {
        let next = !self.schedules_ui.store.global_enabled;
        self.schedules_ui
            .store
            .set_global_enabled(next, now_epoch_ms());
        if let Err(err) = self.schedules_ui.store.save() {
            self.push_toast(ToastTone::Error, err);
        }
    }

    pub(crate) fn toggle_scheduled_task_enabled(&mut self, id: &str) {
        let now = now_epoch_ms();
        let next = self
            .schedules_ui
            .store
            .get(id)
            .map(|t| !t.enabled)
            .unwrap_or(false);
        match self.schedules_ui.store.set_enabled(id, next, now) {
            Ok(_) => {
                if let Err(err) = self.schedules_ui.store.save() {
                    self.push_toast(ToastTone::Error, err);
                }
            }
            Err(err) => {
                self.push_toast(ToastTone::Error, err);
            }
        }
    }

    pub(crate) fn dismiss_missed_scheduled_task(&mut self, id: &str) {
        if self.schedules_ui.store.dismiss_missed(id).is_ok()
            && let Err(err) = self.schedules_ui.store.save()
        {
            self.push_toast(ToastTone::Error, err);
        }
    }

    pub(crate) fn delete_scheduled_task(&mut self, id: &str) {
        if self.schedules_ui.confirm_delete_id.as_deref() == Some(id) {
            self.schedules_ui.confirm_delete_id = None;
        }
        if self.schedules_ui.editing_id.as_deref() == Some(id) {
            self.cancel_schedule_form();
        }
        if let Ok(_task) = self.schedules_ui.store.delete(id)
            && let Err(err) = self.schedules_ui.store.save()
        {
            self.push_toast(ToastTone::Error, err);
        }
    }

    pub(crate) fn request_or_confirm_delete_scheduled_task(&mut self, id: &str) {
        if self.schedules_ui.confirm_delete_id.as_deref() == Some(id) {
            self.delete_scheduled_task(id);
        } else {
            self.schedules_ui.confirm_delete_id = Some(id.to_string());
        }
    }
}

fn chip_btn(
    key: impl Into<String>,
    label: &'static str,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    el().key(key.into())
        .role("button")
        .label(label)
        .checked(active)
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center()
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.accent.alpha(0.14)
        } else {
            p.bg_raised
        })
        .hover(p.bg_hover)
        .on_press(move |s: &mut AppState| on_press(s))
        .child(
            text(label)
                .font(TextStyle::new(12.0, if active { 500.0 } else { 400.0 }))
                .color(if active { p.accent } else { p.text_dim })
                .a11y_hidden(),
        )
}

fn scope_underline_tab(
    key: &'static str,
    label: &'static str,
    count: usize,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    row()
        .key(key)
        .role("tab")
        .label(format!("{label} ({count})"))
        .focusable(true)
        .h(32.0)
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .cursor(Cursor::Pointer)
        .border_sides(
            [0.0, 0.0, 2.0, 0.0],
            if active { p.accent } else { Color::TRANSPARENT },
        )
        .on_press(on_press)
        .child(
            text(label)
                .font(TextStyle::new(12.0, if active { 600.0 } else { 500.0 }))
                .color(if active { p.text } else { p.text_dim })
                .a11y_hidden(),
        )
        .child(
            el().px(6.0)
                .py(1.0)
                .radius(999.0)
                .shrink_by(0.0)
                .fill(if active {
                    p.accent.alpha(0.16)
                } else {
                    p.bg_raised
                })
                .child(
                    text(count.to_string())
                        .font(TextStyle::new(11.0, 500.0).mono())
                        .color(if active {
                            p.accent
                        } else {
                            p.text_dim.alpha(0.65)
                        })
                        .a11y_hidden(),
                ),
        )
}

fn project_label_for_key(state: &AppState, key: &str) -> String {
    state
        .workspace
        .projects()
        .iter()
        .find(|p| p.storage_key == key)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| {
            if key == crate::unsaved::GENERAL_WORKSPACE_KEY {
                "General".to_string()
            } else {
                key.to_string()
            }
        })
}

fn status_filter_chip(
    key: &'static str,
    label: &'static str,
    count: usize,
    dot_color: Option<Color>,
    active: bool,
    p: SeltPalette,
    on_press: impl Fn(&mut AppState) + 'static,
) -> El {
    let mut chip = row()
        .key(key)
        .role("button")
        .label(format!("{label} ({count})"))
        .checked(active)
        .focusable(true)
        .h(24.0)
        .px(10.0)
        .w_fit()
        .shrink_by(0.0)
        .center_y()
        .gap(6.0)
        .radius(6.0)
        .cursor(Cursor::Pointer)
        .fill(if active {
            p.bg_raised
        } else {
            Color::TRANSPARENT
        })
        .hover(p.bg_hover)
        .on_press(on_press);
    if let Some(color) = dot_color {
        chip = chip.child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(color)
                .shrink_by(0.0)
                .a11y_hidden(),
        );
    }
    chip.child(
        text(label)
            .font(TextStyle::new(12.0, 500.0))
            .color(if active { p.text } else { p.text_dim })
            .a11y_hidden(),
    )
    .child(
        text(count.to_string())
            .font(TextStyle::new(11.0, 400.0).mono())
            .color(p.text_dim.alpha(0.65))
            .a11y_hidden(),
    )
}

fn task_matches_filter(
    task: &ScheduledTask,
    filter: ScheduleStatusFilter,
    global_enabled: bool,
) -> bool {
    match filter {
        ScheduleStatusFilter::All => true,
        ScheduleStatusFilter::Active => task.enabled && !task.completed && global_enabled,
        ScheduleStatusFilter::Missed => task.missed_at_ms.is_some(),
        ScheduleStatusFilter::Paused => !task.enabled || (!task.completed && !global_enabled),
    }
}

pub(crate) fn schedules_pane(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(12.0, 400.0).mono();
    let now = now_epoch_ms();
    let active_project = state.active_project_key();
    let active_count = state.schedules_ui.store.active_count();
    let global_enabled = state.schedules_ui.store.global_enabled;
    let project_count = state
        .schedules_ui
        .store
        .tasks()
        .iter()
        .filter(|t| t.project_key == active_project)
        .count();
    let all_count = state.schedules_ui.store.tasks().len();

    let scope_tasks: Vec<&ScheduledTask> = state
        .schedules_ui
        .store
        .tasks()
        .iter()
        .filter(|t| state.schedules_ui.show_all_projects || t.project_key == active_project)
        .collect();
    let scope_all_count = scope_tasks.len();
    let scope_active_count = scope_tasks
        .iter()
        .filter(|t| task_matches_filter(t, ScheduleStatusFilter::Active, global_enabled))
        .count();
    let scope_missed_count = scope_tasks
        .iter()
        .filter(|t| task_matches_filter(t, ScheduleStatusFilter::Missed, global_enabled))
        .count();
    let scope_paused_count = scope_tasks
        .iter()
        .filter(|t| task_matches_filter(t, ScheduleStatusFilter::Paused, global_enabled))
        .count();

    let tier = state.right_pane_tier();
    let is_compact = tier.is_compact();
    let subtitle = if active_count == 0 {
        "Ready".to_string()
    } else {
        format!("{active_count} active")
    };

    let show_global_toggle = !(all_count == 0 && global_enabled);
    let global_label = if global_enabled { "Active" } else { "Paused" };
    let global_dot = if global_enabled { p.green } else { p.yellow };

    let form_is_new = state.schedules_ui.form_open && state.schedules_ui.editing_id.is_none();
    let title_group = row()
        .h(28.0)
        .min_w(0.0)
        .shrink_by(1.0)
        .center_y()
        .gap(6.0)
        .child(
            text("Schedules")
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
                .key("schedules-header-subtitle")
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .min_w(0.0)
                .shrink_by(1.0)
                .truncate(),
        );

    let mut header_actions = row().min_w(0.0).center_y().gap(6.0).flex_wrap();
    if show_global_toggle {
        header_actions = header_actions.child(
            row()
                .key("schedules-global-toggle")
                .role("button")
                .label(global_label)
                .focusable(true)
                .h(24.0)
                .px(10.0)
                .w_fit()
                .shrink_by(0.0)
                .center_y()
                .gap(6.0)
                .radius(999.0)
                .cursor(Cursor::Pointer)
                .fill(global_dot.alpha(0.12))
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.toggle_all_schedules_enabled())
                .child(
                    el().size(6.0, 6.0)
                        .radius(3.0)
                        .fill(global_dot)
                        .a11y_hidden(),
                )
                .child(
                    text(global_label)
                        .font(TextStyle::new(11.5, 500.0))
                        .color(global_dot)
                        .a11y_hidden(),
                ),
        );
    }

    header_actions = header_actions.child(action_pill(
        "schedules-new-btn",
        if form_is_new { "Close Form" } else { "+ New" },
        if form_is_new {
            ButtonStyle::Secondary
        } else {
            ButtonStyle::Primary
        },
        p,
        |s| {
            if s.schedules_ui.form_open && s.schedules_ui.editing_id.is_none() {
                s.cancel_schedule_form();
            } else {
                s.open_new_schedule_form();
            }
        },
    ));
    let header = row()
        .key("schedules-header")
        .w_full()
        .min_w(0.0)
        .min_h(42.0)
        .px(if is_compact { 10.0 } else { 14.0 })
        .py(7.0)
        .items_start()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            row()
                .grow(1.0)
                .min_w(0.0)
                .center_y()
                .justify_between()
                .gap(6.0)
                .flex_wrap()
                .child(title_group)
                .child(header_actions),
        )
        .child(el().h(28.0).center().shrink_by(0.0).child(panel_close_btn(
            "schedules-close",
            "Close Scheduled Tasks",
            p,
            |s, tx| {
                s.close_schedules_panel();
                s.focus_terminal_if_visible(tx);
            },
        )));

    let filter_bar = row()
        .key("schedules-filter-bar")
        .w_full()
        .min_w(0.0)
        .min_h(36.0)
        .px(12.0)
        .center_y()
        .gap(if is_compact { 12.0 } else { 18.0 })
        .flex_wrap()
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(scope_underline_tab(
            "schedules-scope-project",
            "This project",
            project_count,
            !state.schedules_ui.show_all_projects,
            p,
            |s| {
                s.schedules_ui.show_all_projects = false;
                s.schedules_ui.confirm_delete_id = None;
            },
        ))
        .child(scope_underline_tab(
            "schedules-scope-all",
            "All projects",
            all_count,
            state.schedules_ui.show_all_projects,
            p,
            |s| {
                s.schedules_ui.show_all_projects = true;
                s.schedules_ui.confirm_delete_id = None;
            },
        ));

    let mut body = col()
        .w_full()
        .grow(1.0)
        .min_w(0.0)
        .min_h(0.0)
        .padding(if is_compact { 10.0 } else { 16.0 })
        .gap(12.0)
        .scroll(ScrollSpec::default());

    // Load error banner (refusing to overwrite corrupted schedules.json)
    if let Some(load_err) = &state.schedules_ui.store.load_error {
        body = body.child(
            col()
                .key("schedules-load-error-banner")
                .w_full()
                .min_w(0.0)
                .clip_x()
                .px(14.0)
                .py(12.0)
                .gap(4.0)
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.red.alpha(0.08))
                .border(1.0, p.red.alpha(0.35))
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .items_start()
                        .gap(8.0)
                        .child(
                            text("Schedules file could not be loaded (saves paused to prevent data loss)")
                                .font(TextStyle::new(12.0, 600.0))
                                .color(p.red)
                                .grow(1.0)
                                .shrink_by(1.0)
                                .min_w(0.0)
                                .wrap_anywhere(),
                        )
                        .child(crate::copy_button::copy_icon_button::<AppState>(
                            "schedules-load-error-copy",
                            "Copy error",
                            load_err.clone(),
                            p,
                        )),
                )
                .child(
                    text(load_err.clone())
                        .key("schedules-load-error-text")
                        .font(mono)
                        .color(p.text_dim)
                        .w_full()
                        .min_w(0.0)
                        .wrap_anywhere(),
                ),
        );
    }

    if !global_enabled {
        body = body.child(
            row()
                .key("schedules-paused-banner")
                .w_full()
                .min_w(0.0)
                .clip_x()
                .px(14.0)
                .py(12.0)
                .center_y()
                .justify_between()
                .gap(10.0)
                .radius(radius::MD)
                .continuous_corners()
                .fill(p.yellow.alpha(0.08))
                .border(1.0, p.yellow.alpha(0.35))
                .child(
                    text("Scheduler paused — automatic runs are suspended for all tasks. You can still use Run now.")
                        .font(TextStyle::new(12.0, 400.0))
                        .color(p.yellow)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(action_pill(
                    "schedules-resume-all-btn",
                    "Resume all",
                    ButtonStyle::Secondary,
                    p,
                    |s| s.toggle_all_schedules_enabled(),
                )),
        );
    }

    // Create / Edit form
    if state.schedules_ui.form_open {
        body = body.child(schedule_form_card(state, p));
    }

    // Status filter chips (replaces duplicate missed banner)
    if !scope_tasks.is_empty() {
        let filter = state.schedules_ui.status_filter;
        body = body.child(
            row()
                .key("schedules-status-filters")
                .w_full()
                .min_w(0.0)
                .center_y()
                .gap(4.0)
                .flex_wrap()
                .child(status_filter_chip(
                    "schedules-filter-all",
                    "All",
                    scope_all_count,
                    None,
                    filter == ScheduleStatusFilter::All,
                    p,
                    |s| {
                        s.schedules_ui.status_filter = ScheduleStatusFilter::All;
                        s.schedules_ui.confirm_delete_id = None;
                    },
                ))
                .child(status_filter_chip(
                    "schedules-filter-active",
                    "Active",
                    scope_active_count,
                    None,
                    filter == ScheduleStatusFilter::Active,
                    p,
                    |s| {
                        s.schedules_ui.status_filter = ScheduleStatusFilter::Active;
                        s.schedules_ui.confirm_delete_id = None;
                    },
                ))
                .child(status_filter_chip(
                    "schedules-filter-missed",
                    "Missed",
                    scope_missed_count,
                    (scope_missed_count > 0).then_some(p.yellow),
                    filter == ScheduleStatusFilter::Missed,
                    p,
                    |s| {
                        s.schedules_ui.status_filter = ScheduleStatusFilter::Missed;
                        s.schedules_ui.confirm_delete_id = None;
                    },
                ))
                .child(status_filter_chip(
                    "schedules-filter-paused",
                    "Paused",
                    scope_paused_count,
                    None,
                    filter == ScheduleStatusFilter::Paused,
                    p,
                    |s| {
                        s.schedules_ui.status_filter = ScheduleStatusFilter::Paused;
                        s.schedules_ui.confirm_delete_id = None;
                    },
                )),
        );
    }

    // Task list
    let visible_tasks: Vec<&ScheduledTask> = scope_tasks
        .into_iter()
        .filter(|t| task_matches_filter(t, state.schedules_ui.status_filter, global_enabled))
        .collect();

    if visible_tasks.is_empty() {
        let (title, desc) = if scope_all_count == 0 {
            (
                "No scheduled tasks",
                if state.schedules_ui.show_all_projects {
                    "Create one with + New or use /schedule inside any agent terminal."
                } else {
                    "Create one with + New, switch to All projects, or use /schedule."
                },
            )
        } else {
            (
                "No matching tasks",
                "Try another status filter to see your scheduled tasks.",
            )
        };
        body = body.child(
            el().key("schedules-empty")
                .w_full()
                .child(empty_card(title, desc, p)),
        );
    } else {
        let mut list = hairline_container(p).key("schedules-list");
        for (idx, task) in visible_tasks.iter().enumerate() {
            if idx > 0 {
                list = list.child(el().w_full().h(1.0).fill(p.border.alpha(0.45)));
            }
            list = list.child(schedule_task_card(state, task, idx, now, p));
        }
        body = body.child(list);
    }

    col()
        .key("schedules-pane")
        .w_full()
        .h_full()
        .min_w(0.0)
        .min_h(0.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(filter_bar)
        .child(body)
}

fn schedule_form_card(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 400.0).mono();
    let is_edit = state.schedules_ui.editing_id.is_some();
    let kind = state.schedules_ui.kind;

    let kind_row = row()
        .w_full()
        .min_w(0.0)
        .center_y()
        .gap(6.0)
        .flex_wrap()
        .child(chip_btn(
            "schedules-kind-once",
            ScheduleFormKind::Once.label(),
            kind == ScheduleFormKind::Once,
            p,
            |s| {
                s.schedules_ui.blur_inputs();
                s.schedules_ui.kind = ScheduleFormKind::Once;
            },
        ))
        .child(chip_btn(
            "schedules-kind-interval",
            ScheduleFormKind::Interval.label(),
            kind == ScheduleFormKind::Interval,
            p,
            |s| {
                s.schedules_ui.blur_inputs();
                s.schedules_ui.kind = ScheduleFormKind::Interval;
            },
        ))
        .child(chip_btn(
            "schedules-kind-daily",
            ScheduleFormKind::Daily.label(),
            kind == ScheduleFormKind::Daily,
            p,
            |s| {
                s.schedules_ui.blur_inputs();
                s.schedules_ui.kind = ScheduleFormKind::Daily;
            },
        ))
        .child(chip_btn(
            "schedules-kind-weekly",
            ScheduleFormKind::Weekly.label(),
            kind == ScheduleFormKind::Weekly,
            p,
            |s| {
                s.schedules_ui.blur_inputs();
                s.schedules_ui.kind = ScheduleFormKind::Weekly;
            },
        ));

    let mut form = col()
        .key("schedules-form")
        .w_full()
        .px(14.0)
        .py(12.0)
        .gap(10.0)
        .radius(radius::MD)
        .continuous_corners()
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55))
        .child(
            text(if is_edit {
                "Edit scheduled task"
            } else {
                "New scheduled task"
            })
            .font(TextStyle::new(12.5, 600.0))
            .color(p.text),
        )
        .child(
            text_input(&state.schedules_ui.title_input, mono)
                .key("schedules-title-input")
                .label("Task title")
                .single_line()
                .align_y(Align::Center)
                .w_full()
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("Title (e.g. Morning dependency audit)…", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.schedules_ui.title_input),
        )
        .child(
            text_input(&state.schedules_ui.prompt_input, mono)
                .key("schedules-prompt-input")
                .label("Agent prompt")
                .w_full()
                .h(62.0)
                .padding(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder(
                    "Prompt for the agent (runs automatically in a new agent tab)…",
                    p.text_dim,
                )
                .on_edit(|s: &mut AppState| &mut s.schedules_ui.prompt_input),
        )
        .child(kind_row);

    match kind {
        ScheduleFormKind::Once => {
            let date_input = text_input(&state.schedules_ui.date_input, mono)
                .key("schedules-date-input")
                .label("Date (YYYY-MM-DD)")
                .single_line()
                .align_y(Align::Center)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("YYYY-MM-DD", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.schedules_ui.date_input);
            let time_input = text_input(&state.schedules_ui.time_input, mono)
                .key("schedules-time-input")
                .label("Time (HH:MM)")
                .single_line()
                .align_y(Align::Center)
                .min_w(0.0)
                .h(28.0)
                .px(8.0)
                .radius(6.0)
                .fill(p.bg)
                .border(1.0, p.border)
                .color(p.text)
                .placeholder("HH:MM", p.text_dim)
                .on_edit(|s: &mut AppState| &mut s.schedules_ui.time_input);
            let date_time_row = if state.right_pane_tier().is_compact() {
                col()
                    .w_full()
                    .min_w(0.0)
                    .gap(6.0)
                    .child(date_input.w_full())
                    .child(time_input.w_full())
            } else {
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(6.0)
                    .child(date_input.grow(1.0))
                    .child(time_input.w(92.0))
            };
            form = form.child(date_time_row).child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(6.0)
                    .flex_wrap()
                    .child(chip_btn("schedules-preset-15m", "+15m", false, p, |s| {
                        s.apply_schedule_quick_preset("+15m")
                    }))
                    .child(chip_btn("schedules-preset-1h", "+1h", false, p, |s| {
                        s.apply_schedule_quick_preset("+1h")
                    }))
                    .child(chip_btn(
                        "schedules-preset-tmrw",
                        "Tomorrow 09:00",
                        false,
                        p,
                        |s| s.apply_schedule_quick_preset("tomorrow-9am"),
                    )),
            );
        }
        ScheduleFormKind::Interval => {
            form = form
                .child(
                    text_input(&state.schedules_ui.interval_input, mono)
                        .key("schedules-interval-input")
                        .label("Repeat interval")
                        .single_line()
                        .align_y(Align::Center)
                        .w_full()
                        .h(28.0)
                        .px(8.0)
                        .radius(6.0)
                        .fill(p.bg)
                        .border(1.0, p.border)
                        .color(p.text)
                        .placeholder("Interval (e.g. 15m, 1h, 6h, 1d)", p.text_dim)
                        .on_edit(|s: &mut AppState| &mut s.schedules_ui.interval_input),
                )
                .child(
                    row()
                        .w_full()
                        .min_w(0.0)
                        .center_y()
                        .gap(6.0)
                        .flex_wrap()
                        .child(chip_btn("schedules-int-15m", "15m", false, p, |s| {
                            s.apply_schedule_quick_preset("15m")
                        }))
                        .child(chip_btn("schedules-int-30m", "30m", false, p, |s| {
                            s.apply_schedule_quick_preset("30m")
                        }))
                        .child(chip_btn("schedules-int-1h", "1h", false, p, |s| {
                            s.apply_schedule_quick_preset("1h")
                        }))
                        .child(chip_btn("schedules-int-6h", "6h", false, p, |s| {
                            s.apply_schedule_quick_preset("6h")
                        }))
                        .child(chip_btn("schedules-int-1d", "1d", false, p, |s| {
                            s.apply_schedule_quick_preset("1d")
                        })),
                );
        }
        ScheduleFormKind::Daily => {
            form = form.child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(6.0)
                    .flex_wrap()
                    .child(
                        text_input(&state.schedules_ui.time_input, mono)
                            .key("schedules-time-input")
                            .label("Daily time (HH:MM)")
                            .single_line()
                            .align_y(Align::Center)
                            .w(96.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(6.0)
                            .fill(p.bg)
                            .border(1.0, p.border)
                            .color(p.text)
                            .placeholder("09:00", p.text_dim)
                            .on_edit(|s: &mut AppState| &mut s.schedules_ui.time_input),
                    )
                    .child(chip_btn("schedules-daily-09", "09:00", false, p, |s| {
                        s.apply_schedule_quick_preset("09:00")
                    }))
                    .child(chip_btn("schedules-daily-13", "13:00", false, p, |s| {
                        s.apply_schedule_quick_preset("13:00")
                    }))
                    .child(chip_btn("schedules-daily-18", "18:00", false, p, |s| {
                        s.apply_schedule_quick_preset("18:00")
                    })),
            );
        }
        ScheduleFormKind::Weekly => {
            let mut days_row = row().w_full().min_w(0.0).center_y().gap(4.0).flex_wrap();
            for d in 0..7usize {
                let on = state.schedules_ui.weekdays[d];
                days_row = days_row.child(chip_btn(
                    format!("schedules-day-{d}"),
                    weekday_short_label(d as u8),
                    on,
                    p,
                    move |s| s.schedules_ui.weekdays[d] = !s.schedules_ui.weekdays[d],
                ));
            }
            form = form.child(days_row).child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .center_y()
                    .gap(6.0)
                    .flex_wrap()
                    .child(
                        text_input(&state.schedules_ui.time_input, mono)
                            .key("schedules-time-input")
                            .label("Time (HH:MM)")
                            .single_line()
                            .align_y(Align::Center)
                            .w(96.0)
                            .h(28.0)
                            .px(8.0)
                            .radius(6.0)
                            .fill(p.bg)
                            .border(1.0, p.border)
                            .color(p.text)
                            .placeholder("09:00", p.text_dim)
                            .on_edit(|s: &mut AppState| &mut s.schedules_ui.time_input),
                    )
                    .child(chip_btn(
                        "schedules-wk-weekdays",
                        "Weekdays",
                        false,
                        p,
                        |s| s.apply_schedule_quick_preset("weekdays"),
                    ))
                    .child(chip_btn(
                        "schedules-wk-weekends",
                        "Weekends",
                        false,
                        p,
                        |s| s.apply_schedule_quick_preset("weekends"),
                    )),
            );
        }
    }

    form = form.child(
        text_input(&state.schedules_ui.model_input, mono)
            .key("schedules-model-input")
            .label("Optional model override")
            .single_line()
            .align_y(Align::Center)
            .w_full()
            .h(26.0)
            .px(8.0)
            .radius(6.0)
            .fill(p.bg)
            .border(1.0, p.border)
            .color(p.text)
            .placeholder(
                "Optional model (e.g. anthropic/claude-sonnet-4-6)",
                p.text_dim,
            )
            .on_edit(|s: &mut AppState| &mut s.schedules_ui.model_input),
    );

    if let Some(err) = &state.schedules_ui.form_error {
        form = form.child(
            row()
                .w_full()
                .min_w(0.0)
                .items_start()
                .gap(8.0)
                .child(
                    text(err.clone())
                        .key("schedules-form-error")
                        .font(TextStyle::new(11.0, 500.0))
                        .color(p.red)
                        .grow(1.0)
                        .shrink_by(1.0)
                        .min_w(0.0)
                        .wrap_anywhere(),
                )
                .child(crate::copy_button::copy_icon_button::<AppState>(
                    "schedules-form-error-copy",
                    "Copy error",
                    err.clone(),
                    p,
                )),
        );
    }

    form.child(
        row()
            .w_full()
            .min_w(0.0)
            .center_y()
            .gap(6.0)
            .flex_wrap()
            .child(action_pill_sized(
                "schedules-submit-btn",
                if is_edit {
                    "Save changes"
                } else {
                    "Create schedule"
                },
                26.0,
                ButtonStyle::Primary,
                p,
                |s| s.submit_schedule_form(),
            ))
            .child(action_pill_sized(
                "schedules-cancel-btn",
                "Cancel",
                26.0,
                ButtonStyle::Ghost,
                p,
                |s| s.cancel_schedule_form(),
            )),
    )
}

#[cfg(test)]
pub(crate) fn task_status_summary(
    task: &ScheduledTask,
    global_enabled: bool,
    now_ms: u64,
) -> Option<String> {
    if task.completed {
        Some("Completed".to_string())
    } else if !task.enabled {
        Some("Paused".to_string())
    } else if !global_enabled {
        Some("Paused (scheduler)".to_string())
    } else if let Some(next_ms) = task.next_run_at_ms {
        Some(format!(
            "Next: {} ({})",
            epoch_ms_to_local(next_ms).format_datetime(),
            format_relative_time(next_ms, now_ms)
        ))
    } else if task.missed_at_ms.is_some() {
        Some("Missed".to_string())
    } else {
        None
    }
}

fn schedule_task_card(
    state: &AppState,
    task: &ScheduledTask,
    idx: usize,
    now_ms: u64,
    p: SeltPalette,
) -> El {
    let global_enabled = state.schedules_ui.store.global_enabled;
    let is_missed = task.missed_at_ms.is_some();
    let actively_scheduled = task.enabled && !task.completed && global_enabled;
    let dot_color = if is_missed || (task.enabled && !task.completed && !global_enabled) {
        p.yellow
    } else if actively_scheduled {
        p.green
    } else {
        p.text_dim
    };

    let sched_badge = format_task_schedule(&task.schedule);
    let mut meta = Vec::new();
    if let Some(missed_ms) = task.missed_at_ms {
        meta.push(format!(
            "missed {}",
            format_relative_time(missed_ms, now_ms)
        ));
    } else if task.completed {
        meta.push("completed".to_string());
    } else if !task.enabled {
        meta.push("paused".to_string());
    } else if !global_enabled {
        meta.push("paused (scheduler)".to_string());
    } else if let Some(next_ms) = task.next_run_at_ms {
        meta.push(format_relative_time(next_ms, now_ms));
    }
    if task.run_count > 0 {
        let noun = if task.run_count == 1 { "run" } else { "runs" };
        meta.push(format!("{} {noun}", task.run_count));
    }
    if let Some(m) = &task.model {
        meta.push(m.clone());
    }
    if state.schedules_ui.show_all_projects {
        meta.push(project_label_for_key(state, &task.project_key));
    }

    let id_run = task.id.clone();
    let id_dismiss = task.id.clone();
    let id_toggle = task.id.clone();
    let id_edit = task.id.clone();
    let id_del = task.id.clone();
    let delete_armed = state.schedules_ui.confirm_delete_id.as_deref() == Some(task.id.as_str());
    let open_tid = task
        .last_run_terminal_id
        .clone()
        .filter(|tid| state.terminals.tabs.iter().any(|t| &t.id == tid));

    let mut actions = row().shrink_by(0.0).center_y().gap(4.0);
    if let Some(tid) = open_tid {
        actions = actions.child(action_pill(
            format!("schedules-open-run-{idx}"),
            "Open run",
            ButtonStyle::Tinted(p.accent),
            p,
            move |s| {
                s.focus_attention_terminal(&tid);
                s.pending_focus_terminal = true;
            },
        ));
    } else {
        actions = actions.child(action_pill(
            format!("schedules-run-{idx}"),
            "Run now",
            ButtonStyle::Secondary,
            p,
            move |s| {
                if let Err(err) = s.run_scheduled_task_now(&id_run, false) {
                    s.push_toast(ToastTone::Error, err);
                }
            },
        ));
    }
    if is_missed {
        actions = actions.child(action_pill(
            format!("schedules-missed-dismiss-{idx}"),
            "Dismiss",
            ButtonStyle::Ghost,
            p,
            move |s| s.dismiss_missed_scheduled_task(&id_dismiss),
        ));
    }
    actions = actions
        .child(action_pill(
            format!("schedules-toggle-{idx}"),
            if task.enabled { "Pause" } else { "Resume" },
            ButtonStyle::Ghost,
            p,
            move |s| s.toggle_scheduled_task_enabled(&id_toggle),
        ))
        .child(action_pill(
            format!("schedules-edit-{idx}"),
            "Edit",
            ButtonStyle::Ghost,
            p,
            move |s| s.edit_scheduled_task(&id_edit),
        ))
        .child(action_pill(
            format!("schedules-delete-{idx}"),
            if delete_armed { "Confirm" } else { "×" },
            if delete_armed {
                ButtonStyle::Tinted(p.red)
            } else {
                ButtonStyle::Ghost
            },
            p,
            move |s| s.request_or_confirm_delete_scheduled_task(&id_del),
        ));

    let prompt_preview = task
        .prompt
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ");

    let mut main = col()
        .grow(1.0)
        .min_w(0.0)
        .gap(3.0)
        .child(
            row()
                .w_full()
                .center_y()
                .gap(8.0)
                .child(
                    text(task.title.clone())
                        .font(TextStyle::new(12.5, 500.0))
                        .color(if actively_scheduled || is_missed {
                            p.text
                        } else {
                            p.text_dim
                        })
                        .min_w(0.0)
                        .truncate(),
                )
                .child(
                    el().px(7.0)
                        .h(18.0)
                        .center()
                        .radius(999.0)
                        .fill(p.bg_raised)
                        .shrink_by(0.0)
                        .child(
                            text(sched_badge)
                                .font(TextStyle::new(10.5, 500.0).mono())
                                .color(p.text_dim),
                        ),
                ),
        )
        .child(
            text(prompt_preview)
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .min_w(0.0)
                .truncate(),
        );

    if !meta.is_empty() {
        main = main.child(
            text(meta.join(" · "))
                .key(format!("schedules-card-meta-{idx}"))
                .font(TextStyle::new(11.0, 400.0).mono())
                .color(p.text_dim.alpha(0.65))
                .min_w(0.0)
                .truncate(),
        );
    }

    let is_wide = state.right_pane_tier().is_wide();
    let dot = el()
        .mt(6.0)
        .size(6.0, 6.0)
        .radius(3.0)
        .fill(dot_color)
        .shrink_by(0.0);
    let bg = if is_missed {
        p.yellow.alpha(0.04)
    } else {
        p.bg_panel
    };
    if is_wide {
        row()
            .key(format!("schedules-card-{idx}"))
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(12.0)
            .items_start()
            .gap(12.0)
            .fill(bg)
            .hover(p.bg_hover.alpha(0.55))
            .child(dot)
            .child(main)
            .child(actions)
    } else {
        col()
            .key(format!("schedules-card-{idx}"))
            .w_full()
            .min_w(0.0)
            .px(12.0)
            .py(10.0)
            .gap(8.0)
            .fill(bg)
            .hover(p.bg_hover.alpha(0.55))
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .items_start()
                    .gap(10.0)
                    .child(dot)
                    .child(main),
            )
            .child(row().w_full().min_w(0.0).flex_wrap().child(actions))
    }
}
