//! Canonical task scheduler for Selt:
//! 1. Background Plan Board task scheduler (`@every` / `@at`, `ScheduleRunner`).
//! 2. Persistent local-time Scheduled Tasks (`ScheduledTaskStore`) supporting one-shot
//!    date/time (`Once`), repeating intervals (`Interval`), daily (`Daily`), and weekday
//!    recurrences (`Weekly`), with durable atomic persistence and missed-run detection.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use selt_shared::durable_write::durable_atomic_write;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::plan_board::{PlanTask, PlanTaskState, ScheduleSpec, parse_schedule_marker};

pub const MAX_SCHEDULED_TASKS: usize = 100;
pub const MAX_SCHEDULE_TITLE_CHARS: usize = 80;
pub const MAX_SCHEDULE_PROMPT_CHARS: usize = 16_000;
pub const MISSED_GRACE_MS: u64 = 2 * 60_000;
pub const SCHEDULED_TASKS_POLL_MS: u64 = 5_000;

// ---------------------------------------------------------------------------
// Local wall-clock date/time helpers (zero external datetime crates)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalDateTime {
    pub year: i32,
    pub month: u8,   // 1..=12
    pub day: u8,     // 1..=31
    pub hour: u8,    // 0..=23
    pub minute: u8,  // 0..=59
    pub weekday: u8, // 0=Mon .. 6=Sun
}

impl LocalDateTime {
    pub fn day_key(self) -> u32 {
        (self.year.max(0) as u32) * 10_000 + u32::from(self.month) * 100 + u32::from(self.day)
    }

    pub fn format_date(self) -> String {
        format!("{:04}-{:02}-{:02}", self.year, self.month, self.day)
    }

    pub fn format_time(self) -> String {
        format!("{:02}:{:02}", self.hour, self.minute)
    }

    pub fn format_datetime(self) -> String {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}",
            self.year, self.month, self.day, self.hour, self.minute
        )
    }
}

pub fn is_leap_year(year: i32) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

pub fn days_in_month(year: i32, month: u8) -> u8 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Add `delta_days` (>= 0) to a calendar date `(year, month, day)`.
pub fn add_days(mut year: i32, mut month: u8, mut day: u8, mut delta_days: u32) -> (i32, u8, u8) {
    while delta_days > 0 {
        let dim = days_in_month(year, month).max(28);
        if day < dim {
            day += 1;
        } else {
            day = 1;
            if month < 12 {
                month += 1;
            } else {
                month = 1;
                year += 1;
            }
        }
        delta_days -= 1;
    }
    (year, month, day)
}

#[cfg(unix)]
pub fn epoch_ms_to_local(epoch_ms: u64) -> LocalDateTime {
    let secs = (epoch_ms / 1000) as libc::time_t;
    let mut out: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { !libc::localtime_r(&secs, &mut out).is_null() };
    if !ok {
        return epoch_ms_to_utc(epoch_ms);
    }
    let weekday = ((out.tm_wday + 6) % 7) as u8; // Sun(0)->6, Mon(1)->0
    LocalDateTime {
        year: out.tm_year + 1900,
        month: (out.tm_mon + 1).clamp(1, 12) as u8,
        day: out.tm_mday.clamp(1, 31) as u8,
        hour: out.tm_hour.clamp(0, 23) as u8,
        minute: out.tm_min.clamp(0, 59) as u8,
        weekday,
    }
}

#[cfg(not(unix))]
pub fn epoch_ms_to_local(epoch_ms: u64) -> LocalDateTime {
    epoch_ms_to_utc(epoch_ms)
}

pub fn epoch_ms_to_utc(epoch_ms: u64) -> LocalDateTime {
    let secs = epoch_ms / 1000;
    let minute = ((secs / 60) % 60) as u8;
    let hour = ((secs / 3600) % 24) as u8;
    let days = (secs / 86_400) as i64;
    // 1970-01-01 was Thursday (weekday 3 in Mon=0..Sun=6).
    let weekday = (days + 3).rem_euclid(7) as u8;
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = (y + i64::from(m <= 2)) as i32;
    LocalDateTime {
        year,
        month: m as u8,
        day: d as u8,
        hour,
        minute,
        weekday,
    }
}

/// Convert local wall-clock `(year, month, day, hour, minute)` to Unix epoch ms.
#[cfg(unix)]
pub fn local_to_epoch_ms(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Option<u64> {
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || hour > 23 || minute > 59 {
        return None;
    }
    let dim = days_in_month(year, month);
    if day < 1 || day > dim {
        return None;
    }
    let mk = |isdst: libc::c_int| -> libc::time_t {
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        tm.tm_year = year - 1900;
        tm.tm_mon = i32::from(month) - 1;
        tm.tm_mday = i32::from(day);
        tm.tm_hour = i32::from(hour);
        tm.tm_min = i32::from(minute);
        tm.tm_sec = 0;
        tm.tm_isdst = isdst;
        unsafe { libc::mktime(&mut tm) }
    };
    let mut secs = mk(-1);
    if secs < 0 {
        // Retry with tm_isdst = 0 for DST spring-forward gap times where mktime(-1) fails.
        secs = mk(0);
    }
    if secs < 0 {
        return None;
    }
    Some((secs as u64).saturating_mul(1000))
}

#[cfg(not(unix))]
pub fn local_to_epoch_ms(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Option<u64> {
    utc_to_epoch_ms(year, month, day, hour, minute)
}

pub fn utc_to_epoch_ms(year: i32, month: u8, day: u8, hour: u8, minute: u8) -> Option<u64> {
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) || hour > 23 || minute > 59 {
        return None;
    }
    let dim = days_in_month(year, month);
    if day < 1 || day > dim {
        return None;
    }
    let y = i64::from(year) - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = (y - era * 400) as u64;
    let m = u64::from(month);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + u64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;
    if days < 0 {
        return None;
    }
    let secs = (days as u64) * 86_400 + u64::from(hour) * 3600 + u64::from(minute) * 60;
    Some(secs.saturating_mul(1000))
}

/// Convenience local `(hour, minute, YYYYMMDD)` tuple for Plan Board `@at` tasks.
pub fn local_hm_and_day(epoch_ms: u64) -> (u8, u8, u32) {
    let dt = epoch_ms_to_local(epoch_ms);
    (dt.hour, dt.minute, dt.day_key())
}

// ---------------------------------------------------------------------------
// Parsing & formatting helpers shared by UI, slash commands, and agent tool
// ---------------------------------------------------------------------------

pub fn parse_hm(raw: &str) -> Option<(u8, u8)> {
    let trimmed = raw.trim();
    let (h_str, m_str) = trimmed.split_once(':')?;
    if h_str.is_empty() || h_str.len() > 2 || m_str.len() != 2 {
        return None;
    }
    let hour: u8 = h_str.parse().ok()?;
    let minute: u8 = m_str.parse().ok()?;
    (hour <= 23 && minute <= 59).then_some((hour, minute))
}

pub fn parse_ymd(raw: &str) -> Option<(i32, u8, u8)> {
    let trimmed = raw.trim();
    let mut parts = trimmed.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u8 = parts.next()?.parse().ok()?;
    let day: u8 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    if !(1970..=2100).contains(&year) || !(1..=12).contains(&month) {
        return None;
    }
    let dim = days_in_month(year, month);
    (day >= 1 && day <= dim).then_some((year, month, day))
}

/// Parse `"YYYY-MM-DD HH:MM"` or `"YYYY-MM-DDTHH:MM"` in local wall-clock time.
pub fn parse_local_datetime(raw: &str) -> Option<(u64, String)> {
    let trimmed = raw.trim();
    let (date_part, time_part) = trimmed
        .split_once('T')
        .or_else(|| trimmed.split_once(' '))?;
    let (year, month, day) = parse_ymd(date_part)?;
    let (hour, minute) = parse_hm(time_part)?;
    let epoch_ms = local_to_epoch_ms(year, month, day, hour, minute)?;
    let display = epoch_ms_to_local(epoch_ms).format_datetime();
    Some((epoch_ms, display))
}

/// Parse interval strings like `"15m"`, `"2h"`, `"1d"`, or bare minutes `"30"`.
pub fn parse_interval_minutes(raw: &str) -> Option<u64> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let (num_str, mult) = if let Some(s) = trimmed.strip_suffix('m') {
        (s.trim(), 1u64)
    } else if let Some(s) = trimmed.strip_suffix('h') {
        (s.trim(), 60u64)
    } else if let Some(s) = trimmed.strip_suffix('d') {
        (s.trim(), 1_440u64)
    } else {
        (trimmed.as_str(), 1u64)
    };
    let n: u64 = num_str.parse().ok()?;
    let mins = n.checked_mul(mult)?;
    (1..=43_200).contains(&mins).then_some(mins) // 1m .. 30d
}

/// Parse weekday names (`mon,wed,fri`, `lun,mie,vie`, `weekdays`, `weekend`, `daily`, `0..6`).
pub fn parse_weekdays(raw: &str) -> Option<Vec<u8>> {
    let trimmed = raw.trim().to_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    if matches!(trimmed.as_str(), "weekdays" | "workdays" | "mon-fri") {
        return Some(vec![0, 1, 2, 3, 4]);
    }
    if matches!(trimmed.as_str(), "weekend" | "weekends" | "sat-sun") {
        return Some(vec![5, 6]);
    }
    if matches!(trimmed.as_str(), "daily" | "everyday" | "all") {
        return Some(vec![0, 1, 2, 3, 4, 5, 6]);
    }
    let mut days = Vec::new();
    for tok in trimmed.split([',', ' ', '/']).filter(|s| !s.is_empty()) {
        let day = match tok {
            "0" | "mon" | "monday" | "lun" | "lunes" => 0,
            "1" | "tue" | "tues" | "tuesday" | "mar" | "martes" => 1,
            "2" | "wed" | "wednesday" | "mie" | "mié" | "miercoles" | "miércoles" => 2,
            "3" | "thu" | "thur" | "thurs" | "thursday" | "jue" | "jueves" => 3,
            "4" | "fri" | "friday" | "vie" | "viernes" => 4,
            "5" | "sat" | "saturday" | "sab" | "sáb" | "sabado" | "sábado" => 5,
            "6" | "sun" | "sunday" | "dom" | "domingo" => 6,
            _ => return None,
        };
        if !days.contains(&day) {
            days.push(day);
        }
    }
    if days.is_empty() {
        return None;
    }
    days.sort_unstable();
    Some(days)
}

pub fn weekday_short_label(day: u8) -> &'static str {
    match day {
        0 => "Mon",
        1 => "Tue",
        2 => "Wed",
        3 => "Thu",
        4 => "Fri",
        5 => "Sat",
        _ => "Sun",
    }
}

// ---------------------------------------------------------------------------
// Persistent Scheduled Tasks Store
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TaskSchedule {
    Once {
        #[serde(rename = "runAtMs")]
        run_at_ms: u64,
        #[serde(rename = "displayLocal", default)]
        display_local: String,
    },
    Interval {
        #[serde(rename = "everyMinutes")]
        every_minutes: u64,
    },
    Daily {
        hour: u8,
        minute: u8,
    },
    Weekly {
        weekdays: Vec<u8>, // 0=Mon..6=Sun
        hour: u8,
        minute: u8,
    },
}

impl TaskSchedule {
    pub fn is_recurring(&self) -> bool {
        !matches!(self, Self::Once { .. })
    }

    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Once { run_at_ms, .. } => {
                if *run_at_ms == 0 {
                    return Err("One-time schedule requires a valid date and time".into());
                }
                Ok(())
            }
            Self::Interval { every_minutes } => {
                if *every_minutes < 1 || *every_minutes > 43_200 {
                    return Err("Interval must be between 1 minute and 30 days".into());
                }
                Ok(())
            }
            Self::Daily { hour, minute } => {
                if *hour > 23 || *minute > 59 {
                    return Err("Daily time must be HH:MM (00:00-23:59)".into());
                }
                Ok(())
            }
            Self::Weekly {
                weekdays,
                hour,
                minute,
            } => {
                if weekdays.is_empty() || weekdays.iter().any(|&d| d > 6) {
                    return Err("Weekly schedule requires at least one weekday (Mon-Sun)".into());
                }
                if *hour > 23 || *minute > 59 {
                    return Err("Weekly time must be HH:MM (00:00-23:59)".into());
                }
                Ok(())
            }
        }
    }

    pub fn normalized(self) -> Self {
        match self {
            Self::Once {
                run_at_ms,
                display_local,
            } => {
                let display = if display_local.trim().is_empty() {
                    epoch_ms_to_local(run_at_ms).format_datetime()
                } else {
                    display_local.trim().to_string()
                };
                Self::Once {
                    run_at_ms,
                    display_local: display,
                }
            }
            Self::Weekly {
                mut weekdays,
                hour,
                minute,
            } => {
                weekdays.retain(|&d| d <= 6);
                weekdays.sort_unstable();
                weekdays.dedup();
                Self::Weekly {
                    weekdays,
                    hour,
                    minute,
                }
            }
            other => other,
        }
    }
}

pub fn format_task_schedule(schedule: &TaskSchedule) -> String {
    match schedule {
        TaskSchedule::Once {
            run_at_ms,
            display_local,
        } => {
            let label = if display_local.is_empty() {
                epoch_ms_to_local(*run_at_ms).format_datetime()
            } else {
                display_local.clone()
            };
            format!("Once · {label}")
        }
        TaskSchedule::Interval { every_minutes } => {
            if every_minutes.is_multiple_of(1440) {
                format!("Every {}d", every_minutes / 1440)
            } else if every_minutes.is_multiple_of(60) {
                format!("Every {}h", every_minutes / 60)
            } else {
                format!("Every {every_minutes}m")
            }
        }
        TaskSchedule::Daily { hour, minute } => format!("Daily · {hour:02}:{minute:02}"),
        TaskSchedule::Weekly {
            weekdays,
            hour,
            minute,
        } => {
            let days_str = if weekdays == &[0, 1, 2, 3, 4] {
                "Weekdays".to_string()
            } else if weekdays == &[5, 6] {
                "Weekends".to_string()
            } else if weekdays.len() == 7 {
                "Daily".to_string()
            } else {
                weekdays
                    .iter()
                    .map(|&d| weekday_short_label(d))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            format!("{days_str} · {hour:02}:{minute:02}")
        }
    }
}

pub fn format_relative_time(target_ms: u64, now_ms: u64) -> String {
    if target_ms >= now_ms {
        let diff_secs = (target_ms - now_ms) / 1000;
        if diff_secs < 60 {
            return "in <1m".to_string();
        }
        let mins = diff_secs / 60;
        if mins < 60 {
            return format!("in {mins}m");
        }
        let hours = mins / 60;
        let rem_m = mins % 60;
        if hours < 24 {
            return if rem_m == 0 {
                format!("in {hours}h")
            } else {
                format!("in {hours}h {rem_m}m")
            };
        }
        let days = hours / 24;
        let rem_h = hours % 24;
        if rem_h == 0 {
            format!("in {days}d")
        } else {
            format!("in {days}d {rem_h}h")
        }
    } else {
        let diff_mins = (now_ms - target_ms) / 60_000;
        if diff_mins < 1 {
            "due now".to_string()
        } else if diff_mins < 60 {
            format!("overdue {diff_mins}m")
        } else {
            let hours = diff_mins / 60;
            if hours < 24 {
                format!("overdue {hours}h")
            } else {
                format!("overdue {}d", hours / 24)
            }
        }
    }
}

/// Compute the next fire timestamp strictly after `after_ms` using the supplied clock conversion.
pub fn compute_next_run_ms_with<FLocal, FToEpoch>(
    schedule: &TaskSchedule,
    after_ms: u64,
    to_local: FLocal,
    to_epoch: FToEpoch,
) -> Option<u64>
where
    FLocal: Fn(u64) -> LocalDateTime,
    FToEpoch: Fn(i32, u8, u8, u8, u8) -> Option<u64>,
{
    match schedule {
        TaskSchedule::Once { run_at_ms, .. } => (*run_at_ms > after_ms).then_some(*run_at_ms),
        TaskSchedule::Interval { every_minutes } => {
            let step_ms = (*every_minutes).max(1).saturating_mul(60_000);
            Some(after_ms.saturating_add(step_ms))
        }
        TaskSchedule::Daily { hour, minute } => {
            let local = to_local(after_ms);
            for offset in 0..=2u32 {
                let (y, m, d) = add_days(local.year, local.month, local.day, offset);
                if let Some(cand) = to_epoch(y, m, d, *hour, *minute)
                    && cand > after_ms
                {
                    return Some(cand);
                }
            }
            None
        }
        TaskSchedule::Weekly {
            weekdays,
            hour,
            minute,
        } => {
            if weekdays.is_empty() {
                return None;
            }
            let local = to_local(after_ms);
            for offset in 0..=14u32 {
                let weekday = (local.weekday + (offset % 7) as u8) % 7;
                if !weekdays.contains(&weekday) {
                    continue;
                }
                let (y, m, d) = add_days(local.year, local.month, local.day, offset);
                if let Some(cand) = to_epoch(y, m, d, *hour, *minute)
                    && cand > after_ms
                {
                    return Some(cand);
                }
            }
            None
        }
    }
}

pub fn compute_next_run_ms(schedule: &TaskSchedule, after_ms: u64) -> Option<u64> {
    compute_next_run_ms_with(schedule, after_ms, epoch_ms_to_local, local_to_epoch_ms)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduledTask {
    pub id: String,
    pub title: String,
    pub prompt: String,
    pub project_key: String,
    pub cwd: String,
    pub schedule: TaskSchedule,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_terminal_id: Option<String>,
    #[serde(default)]
    pub run_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_at_ms: Option<u64>,
    #[serde(default)]
    pub completed: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone)]
pub struct NewScheduledTask {
    pub title: String,
    pub prompt: String,
    pub project_key: String,
    pub cwd: String,
    pub schedule: TaskSchedule,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScheduledTaskUpdate {
    pub title: String,
    pub prompt: String,
    pub schedule: TaskSchedule,
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedScheduledTasks {
    version: u32,
    #[serde(default = "default_true")]
    global_enabled: bool,
    #[serde(default)]
    tasks: Vec<ScheduledTask>,
}

#[derive(Debug, Clone)]
pub struct ScheduledTaskStore {
    path: Option<PathBuf>,
    pub global_enabled: bool,
    pub load_error: Option<String>,
    tasks: Vec<ScheduledTask>,
}

impl Default for ScheduledTaskStore {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl ScheduledTaskStore {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            global_enabled: true,
            load_error: None,
            tasks: Vec::new(),
        }
    }

    pub fn load(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path.clone()),
            global_enabled: true,
            load_error: None,
            tasks: Vec::new(),
        };
        if path.exists() {
            match fs::read_to_string(&path) {
                Ok(raw) => match serde_json::from_str::<PersistedScheduledTasks>(&raw) {
                    Ok(parsed) => {
                        store.global_enabled = parsed.global_enabled;
                        store.tasks = parsed.tasks;
                    }
                    Err(err) => {
                        store.load_error =
                            Some(format!("Could not parse {}: {err}", path.display()));
                    }
                },
                Err(err) => {
                    store.load_error = Some(format!("Could not read {}: {err}", path.display()));
                }
            }
        }
        store
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn save(&self) -> Result<(), String> {
        if let Some(err) = &self.load_error {
            return Err(format!(
                "Refusing to overwrite schedules file after load error: {err}"
            ));
        }
        let Some(path) = &self.path else {
            return Ok(());
        };
        let payload = PersistedScheduledTasks {
            version: 1,
            global_enabled: self.global_enabled,
            tasks: self.tasks.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&payload)
            .map_err(|e| format!("Failed to serialize schedules: {e}"))?;
        durable_atomic_write(path, &bytes)
            .map_err(|e| format!("Failed to persist {}: {e}", path.display()))
    }

    pub fn set_global_enabled(&mut self, enabled: bool, now_ms: u64) {
        self.set_global_enabled_with(enabled, now_ms, epoch_ms_to_local, local_to_epoch_ms);
    }

    pub fn set_global_enabled_with<FLocal, FToEpoch>(
        &mut self,
        enabled: bool,
        now_ms: u64,
        to_local: FLocal,
        to_epoch: FToEpoch,
    ) where
        FLocal: Fn(u64) -> LocalDateTime + Copy,
        FToEpoch: Fn(i32, u8, u8, u8, u8) -> Option<u64> + Copy,
    {
        let was_enabled = self.global_enabled;
        self.global_enabled = enabled;
        if enabled && !was_enabled {
            // Re-enabling after a global pause must not burst-fire overdue tasks.
            let cutoff = now_ms.saturating_sub(MISSED_GRACE_MS);
            for task in &mut self.tasks {
                if !task.enabled || task.completed {
                    continue;
                }
                if let Some(next) = task.next_run_at_ms
                    && next <= now_ms
                {
                    if next < cutoff || !task.schedule.is_recurring() {
                        task.missed_at_ms = Some(next);
                    }
                    if task.schedule.is_recurring() {
                        task.next_run_at_ms =
                            compute_next_run_ms_with(&task.schedule, now_ms, to_local, to_epoch);
                    } else {
                        task.next_run_at_ms = None;
                    }
                }
            }
        }
    }

    pub fn tasks(&self) -> &[ScheduledTask] {
        &self.tasks
    }

    pub fn get(&self, id: &str) -> Option<&ScheduledTask> {
        self.tasks.iter().find(|t| t.id == id)
    }

    pub fn active_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.enabled && !t.completed && t.next_run_at_ms.is_some())
            .count()
    }

    pub fn missed_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|t| t.missed_at_ms.is_some())
            .count()
    }

    pub fn has_pending_next_run(&self) -> bool {
        self.global_enabled && self.active_count() > 0
    }

    /// Detect tasks whose `next_run_at_ms` passed while Selt was closed (older than
    /// `MISSED_GRACE_MS`). Returns the IDs of tasks newly marked as missed.
    pub fn detect_missed_on_startup(&mut self, now_ms: u64) -> Vec<String> {
        self.detect_missed_on_startup_with(now_ms, epoch_ms_to_local, local_to_epoch_ms)
    }

    pub fn detect_missed_on_startup_with<FLocal, FToEpoch>(
        &mut self,
        now_ms: u64,
        to_local: FLocal,
        to_epoch: FToEpoch,
    ) -> Vec<String>
    where
        FLocal: Fn(u64) -> LocalDateTime + Copy,
        FToEpoch: Fn(i32, u8, u8, u8, u8) -> Option<u64> + Copy,
    {
        if !self.global_enabled {
            return Vec::new();
        }
        let cutoff = now_ms.saturating_sub(MISSED_GRACE_MS);
        let mut missed_ids = Vec::new();
        for task in &mut self.tasks {
            if !task.enabled || task.completed {
                continue;
            }
            if let Some(next) = task.next_run_at_ms
                && next < cutoff
            {
                task.missed_at_ms = Some(next);
                if task.schedule.is_recurring() {
                    task.next_run_at_ms =
                        compute_next_run_ms_with(&task.schedule, now_ms, to_local, to_epoch);
                } else {
                    task.next_run_at_ms = None;
                }
                missed_ids.push(task.id.clone());
            }
        }
        missed_ids
    }

    pub fn create(
        &mut self,
        input: NewScheduledTask,
        now_ms: u64,
    ) -> Result<ScheduledTask, String> {
        self.create_with(input, now_ms, epoch_ms_to_local, local_to_epoch_ms)
    }

    pub fn create_with<FLocal, FToEpoch>(
        &mut self,
        input: NewScheduledTask,
        now_ms: u64,
        to_local: FLocal,
        to_epoch: FToEpoch,
    ) -> Result<ScheduledTask, String>
    where
        FLocal: Fn(u64) -> LocalDateTime + Copy,
        FToEpoch: Fn(i32, u8, u8, u8, u8) -> Option<u64> + Copy,
    {
        if self.tasks.len() >= MAX_SCHEDULED_TASKS {
            return Err(format!(
                "Reached maximum of {MAX_SCHEDULED_TASKS} scheduled tasks"
            ));
        }
        let prompt = input.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("Prompt is required".into());
        }
        if prompt.chars().count() > MAX_SCHEDULE_PROMPT_CHARS {
            return Err(format!(
                "Prompt exceeds {MAX_SCHEDULE_PROMPT_CHARS} characters"
            ));
        }
        let title_raw = input.title.trim();
        let title = if title_raw.is_empty() {
            prompt
                .lines()
                .next()
                .unwrap_or("Scheduled task")
                .chars()
                .take(48)
                .collect::<String>()
        } else {
            title_raw
                .chars()
                .take(MAX_SCHEDULE_TITLE_CHARS)
                .collect::<String>()
        };
        let schedule = input.schedule.normalized();
        schedule.validate()?;

        let next_run = match &schedule {
            TaskSchedule::Once { run_at_ms, .. } => {
                if *run_at_ms <= now_ms.saturating_sub(60_000) {
                    return Err("One-time schedule date/time must be in the future".into());
                }
                Some(*run_at_ms)
            }
            _ => compute_next_run_ms_with(&schedule, now_ms, to_local, to_epoch),
        };

        let short_id = Uuid::new_v4().simple().to_string();
        let id = format!("sched-{}", &short_id[..8]);
        let task = ScheduledTask {
            id,
            title,
            prompt,
            project_key: input.project_key,
            cwd: input.cwd,
            schedule,
            model: input.model.filter(|s| !s.trim().is_empty()),
            effort: input.effort.filter(|s| !s.trim().is_empty()),
            enabled: true,
            created_at_ms: now_ms,
            next_run_at_ms: next_run,
            last_run_at_ms: None,
            last_run_terminal_id: None,
            run_count: 0,
            missed_at_ms: None,
            completed: false,
        };
        self.tasks.push(task.clone());
        Ok(task)
    }

    pub fn update(
        &mut self,
        id: &str,
        patch: ScheduledTaskUpdate,
        now_ms: u64,
    ) -> Result<ScheduledTask, String> {
        let prompt = patch.prompt.trim().to_string();
        if prompt.is_empty() {
            return Err("Prompt is required".into());
        }
        if prompt.chars().count() > MAX_SCHEDULE_PROMPT_CHARS {
            return Err(format!(
                "Prompt exceeds {MAX_SCHEDULE_PROMPT_CHARS} characters"
            ));
        }
        let schedule = patch.schedule.normalized();
        schedule.validate()?;
        let next_run = match &schedule {
            TaskSchedule::Once { run_at_ms, .. } => {
                if *run_at_ms <= now_ms.saturating_sub(60_000) {
                    return Err("One-time schedule date/time must be in the future".into());
                }
                Some(*run_at_ms)
            }
            _ => compute_next_run_ms(&schedule, now_ms),
        };
        let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) else {
            return Err(format!("Scheduled task '{id}' not found"));
        };
        let clean_title = patch.title.trim();
        task.title = if clean_title.is_empty() {
            prompt
                .lines()
                .next()
                .unwrap_or("Scheduled task")
                .chars()
                .take(48)
                .collect()
        } else {
            clean_title.chars().take(MAX_SCHEDULE_TITLE_CHARS).collect()
        };
        let was_finished_or_missed = task.completed || task.missed_at_ms.is_some();
        task.prompt = prompt;
        task.schedule = schedule;
        task.model = patch.model.filter(|s| !s.trim().is_empty());
        task.effort = patch.effort.filter(|s| !s.trim().is_empty());
        if was_finished_or_missed {
            task.enabled = true;
        }
        task.completed = false;
        task.missed_at_ms = None;
        task.next_run_at_ms = if task.enabled { next_run } else { None };
        Ok(task.clone())
    }

    pub fn set_enabled(
        &mut self,
        id: &str,
        enabled: bool,
        now_ms: u64,
    ) -> Result<ScheduledTask, String> {
        let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) else {
            return Err(format!("Scheduled task '{id}' not found"));
        };
        if enabled {
            if let TaskSchedule::Once { run_at_ms, .. } = &task.schedule
                && *run_at_ms <= now_ms
            {
                return Err(
                    "One-time schedule is in the past; edit its date/time or click Run now".into(),
                );
            }
            task.enabled = true;
            task.completed = false;
            task.missed_at_ms = None;
            task.next_run_at_ms = match &task.schedule {
                TaskSchedule::Once { run_at_ms, .. } => Some(*run_at_ms),
                _ => compute_next_run_ms(&task.schedule, now_ms),
            };
        } else {
            task.enabled = false;
            task.next_run_at_ms = None;
        }
        Ok(task.clone())
    }

    pub fn dismiss_missed(&mut self, id: &str) -> Result<ScheduledTask, String> {
        let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) else {
            return Err(format!("Scheduled task '{id}' not found"));
        };
        task.missed_at_ms = None;
        if !task.schedule.is_recurring() && task.next_run_at_ms.is_none() {
            task.completed = true;
            task.enabled = false;
        }
        Ok(task.clone())
    }

    pub fn delete(&mut self, id: &str) -> Result<ScheduledTask, String> {
        let Some(pos) = self.tasks.iter().position(|t| t.id == id) else {
            return Err(format!("Scheduled task '{id}' not found"));
        };
        Ok(self.tasks.remove(pos))
    }

    pub fn set_last_run_terminal_id(&mut self, id: &str, terminal_id: String) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
            task.last_run_terminal_id = Some(terminal_id);
        }
    }

    pub fn revert_failed_run(&mut self, id: &str) {
        if let Some(task) = self.tasks.iter_mut().find(|t| t.id == id) {
            task.run_count = task.run_count.saturating_sub(1);
        }
    }

    /// Record a manual or automatic launch of task `id`.
    pub fn record_run(
        &mut self,
        id: &str,
        now_ms: u64,
        terminal_id: Option<String>,
        advance_schedule: bool,
    ) -> Option<ScheduledTask> {
        let task = self.tasks.iter_mut().find(|t| t.id == id)?;
        task.last_run_at_ms = Some(now_ms);
        task.last_run_terminal_id = terminal_id;
        task.run_count = task.run_count.saturating_add(1);
        task.missed_at_ms = None;
        if advance_schedule {
            if task.schedule.is_recurring() {
                if task.enabled {
                    task.next_run_at_ms = compute_next_run_ms(&task.schedule, now_ms);
                }
            } else {
                task.completed = true;
                task.enabled = false;
                task.next_run_at_ms = None;
            }
        }
        Some(task.clone())
    }

    /// Poll all enabled tasks due at `now_ms`, advancing their schedules so each occurrence
    /// fires at most once.
    pub fn poll_due(&mut self, now_ms: u64) -> Vec<ScheduledTask> {
        self.poll_due_with(now_ms, epoch_ms_to_local, local_to_epoch_ms)
    }

    pub fn poll_due_with<FLocal, FToEpoch>(
        &mut self,
        now_ms: u64,
        to_local: FLocal,
        to_epoch: FToEpoch,
    ) -> Vec<ScheduledTask>
    where
        FLocal: Fn(u64) -> LocalDateTime + Copy,
        FToEpoch: Fn(i32, u8, u8, u8, u8) -> Option<u64> + Copy,
    {
        if !self.global_enabled {
            return Vec::new();
        }
        let cutoff = now_ms.saturating_sub(MISSED_GRACE_MS);
        let mut fired = Vec::new();
        for task in &mut self.tasks {
            if !task.enabled || task.completed {
                continue;
            }
            let Some(next) = task.next_run_at_ms else {
                continue;
            };
            if next < cutoff {
                // System slept or was suspended across the scheduled window: record missed
                // and advance instead of burst-firing stale occurrences.
                task.missed_at_ms = Some(next);
                if task.schedule.is_recurring() {
                    task.next_run_at_ms =
                        compute_next_run_ms_with(&task.schedule, now_ms, to_local, to_epoch);
                } else {
                    task.next_run_at_ms = None;
                }
            } else if next <= now_ms {
                task.last_run_at_ms = Some(now_ms);
                task.run_count = task.run_count.saturating_add(1);
                task.missed_at_ms = None;
                if task.schedule.is_recurring() {
                    task.next_run_at_ms =
                        compute_next_run_ms_with(&task.schedule, now_ms, to_local, to_epoch);
                } else {
                    task.completed = true;
                    task.enabled = false;
                    task.next_run_at_ms = None;
                }
                fired.push(task.clone());
            }
        }
        fired
    }
}

// ---------------------------------------------------------------------------
// Legacy Plan Board inline `@every` / `@at` marker runner
// ---------------------------------------------------------------------------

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

    #[test]
    fn scheduled_task_store_handles_once_interval_daily_weekly_missed_and_persistence() {
        let dir = std::env::temp_dir().join(format!("selt-sched-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("schedules.json");

        // Fixed UTC anchor: 2026-12-17 10:00:00 UTC (Thursday, weekday = 3)
        let now = utc_to_epoch_ms(2026, 12, 17, 10, 0).unwrap();
        assert_eq!(epoch_ms_to_utc(now).weekday, 3);

        let mut store = ScheduledTaskStore::load(file.clone());

        // 1. One-shot task at 10:30 UTC
        let once_ms = utc_to_epoch_ms(2026, 12, 17, 10, 30).unwrap();
        let once = store
            .create_with(
                NewScheduledTask {
                    title: "Release check".into(),
                    prompt: "Check release notes".into(),
                    project_key: "proj-a".into(),
                    cwd: "/tmp".into(),
                    schedule: TaskSchedule::Once {
                        run_at_ms: once_ms,
                        display_local: "2026-12-17 10:30".into(),
                    },
                    model: None,
                    effort: None,
                },
                now,
                epoch_ms_to_utc,
                utc_to_epoch_ms,
            )
            .unwrap();
        assert_eq!(once.next_run_at_ms, Some(once_ms));

        // 2. Interval every 15m
        let interval = store
            .create_with(
                NewScheduledTask {
                    title: "Build watch".into(),
                    prompt: "Run cargo check".into(),
                    project_key: "proj-a".into(),
                    cwd: "/tmp".into(),
                    schedule: TaskSchedule::Interval { every_minutes: 15 },
                    model: Some("openai/gpt-5.4".into()),
                    effort: Some("medium".into()),
                },
                now,
                epoch_ms_to_utc,
                utc_to_epoch_ms,
            )
            .unwrap();
        assert_eq!(interval.next_run_at_ms, Some(now + 15 * 60_000));

        // 3. Daily at 09:00 -> since now is 10:00, next run is tomorrow 2026-12-18 09:00.
        let daily = store
            .create_with(
                NewScheduledTask {
                    title: "Morning audit".into(),
                    prompt: "Review dependencies".into(),
                    project_key: "proj-b".into(),
                    cwd: "/tmp".into(),
                    schedule: TaskSchedule::Daily { hour: 9, minute: 0 },
                    model: None,
                    effort: None,
                },
                now,
                epoch_ms_to_utc,
                utc_to_epoch_ms,
            )
            .unwrap();
        assert_eq!(daily.next_run_at_ms, utc_to_epoch_ms(2026, 12, 18, 9, 0));

        // 4. Weekly Mon+Fri at 08:30 -> from Thu Dec 17, next run is Fri Dec 18 08:30.
        let weekly = store
            .create_with(
                NewScheduledTask {
                    title: "Weekly digest".into(),
                    prompt: "Summarize git log".into(),
                    project_key: "proj-b".into(),
                    cwd: "/tmp".into(),
                    schedule: TaskSchedule::Weekly {
                        weekdays: vec![4, 0, 4], // unsorted + dup -> normalized to [0, 4]
                        hour: 8,
                        minute: 30,
                    },
                    model: None,
                    effort: None,
                },
                now,
                epoch_ms_to_utc,
                utc_to_epoch_ms,
            )
            .unwrap();
        assert_eq!(weekly.next_run_at_ms, utc_to_epoch_ms(2026, 12, 18, 8, 30));
        assert_eq!(format_task_schedule(&weekly.schedule), "Mon, Fri · 08:30");

        // Persist and reload from disk!
        store.save().unwrap();
        let mut reloaded = ScheduledTaskStore::load(file.clone());
        assert_eq!(reloaded.tasks().len(), 4);

        // Simulate firing at 10:15 -> `interval` fires once and advances to 10:30.
        let interval_due_ms = now + 15 * 60_000;
        let due_15 = reloaded.poll_due_with(interval_due_ms, epoch_ms_to_utc, utc_to_epoch_ms);
        assert_eq!(due_15.len(), 1);
        assert_eq!(due_15[0].id, interval.id);

        // Simulate firing at 10:30 -> both `interval` (due 10:30) and `once` (due 10:30) fire.
        let due = reloaded.poll_due_with(once_ms, epoch_ms_to_utc, utc_to_epoch_ms);
        assert_eq!(due.len(), 2);
        let once_after = reloaded.get(&once.id).unwrap();
        assert!(once_after.completed);
        assert!(!once_after.enabled);
        assert_eq!(once_after.next_run_at_ms, None);
        assert_eq!(once_after.run_count, 1);

        let interval_after = reloaded.get(&interval.id).unwrap();
        assert!(interval_after.enabled);
        assert_eq!(interval_after.next_run_at_ms, Some(once_ms + 15 * 60_000));

        // Simulate app closed for 2 days -> reopen at 2026-12-19 12:00 UTC -> missed detection!
        let reopen_ms = utc_to_epoch_ms(2026, 12, 19, 12, 0).unwrap();
        let missed =
            reloaded.detect_missed_on_startup_with(reopen_ms, epoch_ms_to_utc, utc_to_epoch_ms);
        assert_eq!(missed.len(), 3); // interval, daily, weekly (once was already completed)
        assert_eq!(reloaded.missed_count(), 3);
        // Recurring tasks advance to future next_run so they won't burst-fire.
        assert!(reloaded.get(&daily.id).unwrap().next_run_at_ms.unwrap() > reopen_ms);
        // Dismissing missed clears the flag.
        reloaded.dismiss_missed(&daily.id).unwrap();
        assert_eq!(reloaded.missed_count(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parsers_validate_dates_times_intervals_and_weekdays() {
        assert_eq!(parse_hm("09:30"), Some((9, 30)));
        assert_eq!(parse_hm("24:00"), None);
        assert_eq!(parse_ymd("2026-02-29"), None); // not leap year
        assert_eq!(parse_ymd("2028-02-29"), Some((2028, 2, 29)));
        assert_eq!(parse_interval_minutes("30m"), Some(30));
        assert_eq!(parse_interval_minutes("2h"), Some(120));
        assert_eq!(parse_interval_minutes("1d"), Some(1440));
        assert_eq!(parse_interval_minutes("0m"), None);
        assert_eq!(parse_weekdays("mon,wed,fri"), Some(vec![0, 2, 4]));
        assert_eq!(parse_weekdays("lun,vie"), Some(vec![0, 4]));
        assert_eq!(parse_weekdays("MIÉ, SÁB"), Some(vec![2, 5]));
        assert_eq!(parse_weekdays("weekdays"), Some(vec![0, 1, 2, 3, 4]));
        assert_eq!(parse_weekdays("bogus"), None);
    }

    #[test]
    fn corrupt_schedules_file_refuses_overwrite_and_sleep_does_not_burst_fire() {
        let dir = std::env::temp_dir().join(format!("selt-sched-audit-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("schedules.json");
        fs::write(&file, "{ not valid json").unwrap();

        let corrupt = ScheduledTaskStore::load(file.clone());
        assert!(corrupt.load_error.is_some());
        assert!(corrupt.save().is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ not valid json");

        // Laptop sleep + global pause must not burst-fire stale occurrences.
        let now = utc_to_epoch_ms(2026, 12, 17, 10, 0).unwrap();
        let mut store = ScheduledTaskStore::in_memory();
        let task = store
            .create_with(
                NewScheduledTask {
                    title: "Every 10m".into(),
                    prompt: "Check".into(),
                    project_key: "p".into(),
                    cwd: "/tmp".into(),
                    schedule: TaskSchedule::Interval { every_minutes: 10 },
                    model: None,
                    effort: None,
                },
                now,
                epoch_ms_to_utc,
                utc_to_epoch_ms,
            )
            .unwrap();
        // Wake 1 hour later -> marked missed & advanced, zero burst-fires.
        let later = now + 60 * 60_000;
        let fired = store.poll_due_with(later, epoch_ms_to_utc, utc_to_epoch_ms);
        assert!(fired.is_empty());
        let after = store.get(&task.id).unwrap();
        assert!(after.missed_at_ms.is_some());
        assert!(after.next_run_at_ms.unwrap() > later);

        // Global pause -> re-enable 1 hour later -> advances instead of firing.
        store.set_global_enabled_with(false, later, epoch_ms_to_utc, utc_to_epoch_ms);
        let much_later = later + 60 * 60_000;
        store.set_global_enabled_with(true, much_later, epoch_ms_to_utc, utc_to_epoch_ms);
        assert!(
            store
                .poll_due_with(much_later, epoch_ms_to_utc, utc_to_epoch_ms)
                .is_empty()
        );
        assert!(store.get(&task.id).unwrap().next_run_at_ms.unwrap() > much_later);

        let _ = fs::remove_dir_all(&dir);
    }
}
