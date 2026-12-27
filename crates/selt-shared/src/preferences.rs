//! Canonical application preferences and disk-compatible normalization.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::commands::{COMMAND_DEFINITIONS, ShortcutMap, default_shortcuts};
use crate::permissions::{AgentPermissionMode, sanitize_permission_mode};

pub const MAX_OPEN_PROJECTS: usize = 12;
const MAX_SHORTCUT_LENGTH: usize = 64;
const MAX_RECENT_MODELS: usize = 12;
const MAX_PROVIDER_ID_LENGTH: usize = 64;
const MAX_MODEL_ID_LENGTH: usize = 256;
const MAX_RECENT_FILES: usize = 20;
const MAX_RECENT_PATH_LENGTH: usize = 1024;

pub const CODE_FONT_FAMILIES: &[&str] = &[
    "",
    "Departure Mono",
    "SF Mono",
    "Menlo",
    "Monaco",
    "JetBrains Mono",
    "Cascadia Code",
    "Cascadia Mono",
    "Fira Code",
    "IBM Plex Mono",
    "Source Code Pro",
    "Consolas",
    "Courier New",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ThemeId {
    #[default]
    #[serde(rename = "dark")]
    Dark,
    #[serde(rename = "light")]
    Light,
    #[serde(rename = "high-contrast")]
    HighContrast,
    #[serde(rename = "atom")]
    Atom,
}

impl ThemeId {
    pub const ALL: [ThemeId; 4] = [
        ThemeId::Dark,
        ThemeId::Light,
        ThemeId::HighContrast,
        ThemeId::Atom,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ThemeId::Dark => "dark",
            ThemeId::Light => "light",
            ThemeId::HighContrast => "high-contrast",
            ThemeId::Atom => "atom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            ThemeId::Dark => "Dark",
            ThemeId::Light => "Light",
            ThemeId::HighContrast => "High Contrast",
            ThemeId::Atom => "Atom",
        }
    }
}

impl std::str::FromStr for ThemeId {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "dark" => Ok(ThemeId::Dark),
            "light" => Ok(ThemeId::Light),
            "high-contrast" => Ok(ThemeId::HighContrast),
            "atom" => Ok(ThemeId::Atom),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompanionBindMode {
    #[default]
    Loopback,
    Tailscale,
    Tunnel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AlertSound {
    #[default]
    Off,
    Ping,
    Glass,
    Hero,
    Pop,
    Tink,
    Submarine,
    Purr,
    Funk,
    Sosumi,
    Basso,
}

impl AlertSound {
    pub const ALL: [AlertSound; 11] = [
        AlertSound::Off,
        AlertSound::Ping,
        AlertSound::Glass,
        AlertSound::Hero,
        AlertSound::Pop,
        AlertSound::Tink,
        AlertSound::Submarine,
        AlertSound::Purr,
        AlertSound::Funk,
        AlertSound::Sosumi,
        AlertSound::Basso,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            AlertSound::Off => "off",
            AlertSound::Ping => "ping",
            AlertSound::Glass => "glass",
            AlertSound::Hero => "hero",
            AlertSound::Pop => "pop",
            AlertSound::Tink => "tink",
            AlertSound::Submarine => "submarine",
            AlertSound::Purr => "purr",
            AlertSound::Funk => "funk",
            AlertSound::Sosumi => "sosumi",
            AlertSound::Basso => "basso",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            AlertSound::Off => "Off",
            AlertSound::Ping => "Ping",
            AlertSound::Glass => "Glass",
            AlertSound::Hero => "Hero",
            AlertSound::Pop => "Pop",
            AlertSound::Tink => "Tink",
            AlertSound::Submarine => "Submarine",
            AlertSound::Purr => "Purr",
            AlertSound::Funk => "Funk",
            AlertSound::Sosumi => "Sosumi",
            AlertSound::Basso => "Basso",
        }
    }

    pub const fn macos_system_sound_name(self) -> Option<&'static str> {
        match self {
            AlertSound::Off => None,
            AlertSound::Ping => Some("Ping"),
            AlertSound::Glass => Some("Glass"),
            AlertSound::Hero => Some("Hero"),
            AlertSound::Pop => Some("Pop"),
            AlertSound::Tink => Some("Tink"),
            AlertSound::Submarine => Some("Submarine"),
            AlertSound::Purr => Some("Purr"),
            AlertSound::Funk => Some("Funk"),
            AlertSound::Sosumi => Some("Sosumi"),
            AlertSound::Basso => Some("Basso"),
        }
    }
}

impl std::str::FromStr for AlertSound {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(AlertSound::Off),
            "ping" => Ok(AlertSound::Ping),
            "glass" => Ok(AlertSound::Glass),
            "hero" => Ok(AlertSound::Hero),
            "pop" => Ok(AlertSound::Pop),
            "tink" => Ok(AlertSound::Tink),
            "submarine" => Ok(AlertSound::Submarine),
            "purr" => Ok(AlertSound::Purr),
            "funk" => Ok(AlertSound::Funk),
            "sosumi" => Ok(AlertSound::Sosumi),
            "basso" => Ok(AlertSound::Basso),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SoundEvent {
    Blocked,
    TaskDone,
    RunFailed,
    VerifyPassed,
    VerifyFailed,
    Scheduled,
    TerminalBell,
}

impl SoundEvent {
    pub const ALL: [SoundEvent; 7] = [
        SoundEvent::Blocked,
        SoundEvent::TaskDone,
        SoundEvent::RunFailed,
        SoundEvent::VerifyPassed,
        SoundEvent::VerifyFailed,
        SoundEvent::Scheduled,
        SoundEvent::TerminalBell,
    ];

    pub const fn slug(self) -> &'static str {
        match self {
            SoundEvent::Blocked => "blocked",
            SoundEvent::TaskDone => "task-done",
            SoundEvent::RunFailed => "run-failed",
            SoundEvent::VerifyPassed => "verify-passed",
            SoundEvent::VerifyFailed => "verify-failed",
            SoundEvent::Scheduled => "scheduled",
            SoundEvent::TerminalBell => "terminal-bell",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            SoundEvent::Blocked => "Blocked / Approval",
            SoundEvent::TaskDone => "Turn finished",
            SoundEvent::RunFailed => "Run failed",
            SoundEvent::VerifyPassed => "Verify passed",
            SoundEvent::VerifyFailed => "Verify failed",
            SoundEvent::Scheduled => "Scheduled task",
            SoundEvent::TerminalBell => "Terminal bell",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            SoundEvent::Blocked => {
                "Agent waits on permission, subagent approval, or Web Preview handoff"
            }
            SoundEvent::TaskDone => "Agent turn finishes cleanly",
            SoundEvent::RunFailed => "Agent run fails or settles with an error",
            SoundEvent::VerifyPassed => "Background verify or checks command passes",
            SoundEvent::VerifyFailed => "Background verify fails, times out, or blocks a Plan task",
            SoundEvent::Scheduled => "Scheduled task launches automatically or was missed",
            SoundEvent::TerminalBell => "Shell or CLI emits a terminal bell (BEL)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoundAlertsConfig {
    pub enabled: bool,
    pub only_when_unfocused: bool,
    pub blocked: AlertSound,
    pub task_done: AlertSound,
    pub run_failed: AlertSound,
    pub verify_passed: AlertSound,
    pub verify_failed: AlertSound,
    pub scheduled: AlertSound,
    pub terminal_bell: AlertSound,
}

impl Default for SoundAlertsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            only_when_unfocused: true,
            blocked: AlertSound::Ping,
            task_done: AlertSound::Off,
            run_failed: AlertSound::Basso,
            verify_passed: AlertSound::Off,
            verify_failed: AlertSound::Off,
            scheduled: AlertSound::Off,
            terminal_bell: AlertSound::Off,
        }
    }
}

impl SoundAlertsConfig {
    const fn legacy_noisy_defaults() -> Self {
        Self {
            enabled: true,
            only_when_unfocused: false,
            blocked: AlertSound::Ping,
            task_done: AlertSound::Glass,
            run_failed: AlertSound::Basso,
            verify_passed: AlertSound::Hero,
            verify_failed: AlertSound::Sosumi,
            scheduled: AlertSound::Pop,
            terminal_bell: AlertSound::Tink,
        }
    }

    pub const fn sound_for(&self, event: SoundEvent) -> AlertSound {
        match event {
            SoundEvent::Blocked => self.blocked,
            SoundEvent::TaskDone => self.task_done,
            SoundEvent::RunFailed => self.run_failed,
            SoundEvent::VerifyPassed => self.verify_passed,
            SoundEvent::VerifyFailed => self.verify_failed,
            SoundEvent::Scheduled => self.scheduled,
            SoundEvent::TerminalBell => self.terminal_bell,
        }
    }

    pub fn set_sound(&mut self, event: SoundEvent, sound: AlertSound) {
        match event {
            SoundEvent::Blocked => self.blocked = sound,
            SoundEvent::TaskDone => self.task_done = sound,
            SoundEvent::RunFailed => self.run_failed = sound,
            SoundEvent::VerifyPassed => self.verify_passed = sound,
            SoundEvent::VerifyFailed => self.verify_failed = sound,
            SoundEvent::Scheduled => self.scheduled = sound,
            SoundEvent::TerminalBell => self.terminal_bell = sound,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentModel {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentFile {
    pub project_id: String,
    pub rel_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppPreferences {
    pub theme: ThemeId,
    pub editor_font_size: u8,
    pub terminal_font_size: u8,
    pub font_family: String,
    pub word_wrap: bool,
    pub minimap: bool,
    pub shortcuts: ShortcutMap,
    pub open_projects: Vec<String>,
    pub active_project: Option<String>,
    pub show_thinking: bool,
    pub auto_open_agent_files: bool,
    pub recent_models: Vec<RecentModel>,
    pub recent_files: Vec<RecentFile>,
    pub default_effort: Option<String>,
    pub summary_model: Option<String>,
    pub subagent_model: Option<String>,
    pub subagent_effort: Option<String>,
    pub default_permissions: AgentPermissionMode,
    pub notify_on_blocked: bool,
    pub notify_on_verify: bool,
    pub notify_on_task_done: bool,
    pub notify_only_when_unfocused: bool,
    pub sound_alerts: SoundAlertsConfig,
    pub companion_enabled: bool,
    pub companion_bind_mode: CompanionBindMode,
    pub companion_port: u16,
}

impl Default for AppPreferences {
    fn default() -> Self {
        default_app_preferences()
    }
}

pub fn default_app_preferences() -> AppPreferences {
    AppPreferences {
        theme: ThemeId::Dark,
        editor_font_size: 13,
        terminal_font_size: 13,
        font_family: String::new(),
        word_wrap: false,
        minimap: true,
        shortcuts: default_shortcuts(),
        open_projects: Vec::new(),
        active_project: None,
        show_thinking: true,
        auto_open_agent_files: true,
        recent_models: Vec::new(),
        recent_files: Vec::new(),
        default_effort: None,
        summary_model: None,
        subagent_model: None,
        subagent_effort: None,
        default_permissions: AgentPermissionMode::Ask,
        notify_on_blocked: true,
        notify_on_verify: true,
        notify_on_task_done: false,
        notify_only_when_unfocused: true,
        sound_alerts: SoundAlertsConfig::default(),
        companion_enabled: false,
        companion_bind_mode: CompanionBindMode::Loopback,
        companion_port: 0,
    }
}

fn is_shortcut_modifier(part: &str) -> bool {
    matches!(
        part,
        "CmdOrCtrl" | "Command" | "Ctrl" | "Alt" | "Shift" | "Super"
    )
}

fn is_shortcut_special_key(key: &str) -> bool {
    matches!(
        key,
        "Enter"
            | "Escape"
            | "Space"
            | "Tab"
            | "Backspace"
            | "Delete"
            | "Insert"
            | "Home"
            | "End"
            | "PageUp"
            | "PageDown"
            | "Up"
            | "Down"
            | "Left"
            | "Right"
            | "-"
            | "="
            | "["
            | "]"
            | "\\"
            | ";"
            | "'"
            | ","
            | "."
            | "/"
            | "`"
    )
}

fn is_valid_shortcut(value: &str) -> bool {
    if value.is_empty() {
        return true;
    }
    let mut parts: Vec<&str> = value.split('+').collect();
    let Some(key) = parts.pop() else {
        return false;
    };
    let mut seen_mods = HashSet::new();
    for part in parts {
        if !is_shortcut_modifier(part) || !seen_mods.insert(part) {
            return false;
        }
    }
    let single_alnum = key.len() == 1
        && key
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit());
    let f_key = key
        .strip_prefix('F')
        .is_some_and(|rest| matches!(rest.parse::<u8>(), Ok(1..=12)) && !rest.starts_with('0'));
    single_alnum || f_key || is_shortcut_special_key(key)
}

pub fn sanitize_shortcut_map(raw: Option<&Value>, fallback: &ShortcutMap) -> ShortcutMap {
    let input_obj = raw.and_then(|v| v.as_object());
    let mut result = ShortcutMap::new();
    let mut used = HashSet::new();

    for def in COMMAND_DEFINITIONS {
        let command = def.command;
        let fallback_val = fallback.get(command).map(String::as_str).unwrap_or("");
        let candidate = input_obj
            .and_then(|obj| obj.get(command))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or(fallback_val);

        if candidate.len() > MAX_SHORTCUT_LENGTH
            || !is_valid_shortcut(candidate)
            || (!candidate.is_empty() && used.contains(candidate))
        {
            result.insert(command.to_string(), String::new());
            continue;
        }
        if !candidate.is_empty() {
            used.insert(candidate.to_string());
        }
        result.insert(command.to_string(), candidate.to_string());
    }
    result
}

fn clamp_font_size(raw: Option<&Value>, fallback: u8) -> u8 {
    let Some(num) = raw.and_then(|v| v.as_f64()) else {
        return fallback;
    };
    if !num.is_finite() {
        return fallback;
    }
    (num.round() as i64).clamp(10, 20) as u8
}

fn sanitize_font_family(raw: Option<&Value>, fallback: &str) -> String {
    let Some(s) = raw.and_then(|v| v.as_str()) else {
        return fallback.to_string();
    };
    if CODE_FONT_FAMILIES.contains(&s) {
        s.to_string()
    } else {
        fallback.to_string()
    }
}

fn sanitize_open_projects(raw: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in arr {
        let Some(s) = entry.as_str() else {
            continue;
        };
        if s.is_empty() || s.len() > 1024 || !seen.insert(s.to_string()) {
            continue;
        }
        out.push(s.to_string());
        if out.len() >= MAX_OPEN_PROJECTS {
            break;
        }
    }
    out
}

fn sanitize_active_project(raw: Option<&Value>) -> Option<String> {
    let s = raw.and_then(|v| v.as_str())?;
    if s.is_empty() || s.len() > 1024 {
        None
    } else {
        Some(s.to_string())
    }
}

fn sanitize_recent_models(raw: Option<&Value>) -> Vec<RecentModel> {
    let Some(Value::Array(arr)) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(provider) = obj.get("provider").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(model) = obj.get("model").and_then(|v| v.as_str()) else {
            continue;
        };
        let provider = provider.trim();
        let model = model.trim();
        if provider.is_empty()
            || provider.len() > MAX_PROVIDER_ID_LENGTH
            || provider.contains('/')
            || model.is_empty()
            || model.len() > MAX_MODEL_ID_LENGTH
            || !seen.insert(provider.to_string())
        {
            continue;
        }
        out.push(RecentModel {
            provider: provider.to_string(),
            model: model.to_string(),
        });
        if out.len() >= MAX_RECENT_MODELS {
            break;
        }
    }
    out
}

fn sanitize_recent_files(raw: Option<&Value>) -> Vec<RecentFile> {
    let Some(Value::Array(arr)) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for entry in arr {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(project_id) = obj.get("projectId").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(rel_path) = obj.get("relPath").and_then(|v| v.as_str()) else {
            continue;
        };
        let project_id = project_id.trim();
        let rel_path = rel_path.trim();
        if project_id.is_empty()
            || project_id.len() > MAX_PROVIDER_ID_LENGTH
            || project_id.contains('\\')
            || project_id.contains('\0')
            || rel_path.is_empty()
            || rel_path.len() > MAX_RECENT_PATH_LENGTH
            || rel_path.contains('\\')
            || rel_path.contains('\0')
            || rel_path.starts_with('/')
            || rel_path.split('/').any(|seg| seg == "..")
        {
            continue;
        }
        let key = format!("{project_id}\0{rel_path}");
        if seen.insert(key) {
            out.push(RecentFile {
                project_id: project_id.to_string(),
                rel_path: rel_path.to_string(),
            });
            if out.len() >= MAX_RECENT_FILES {
                break;
            }
        }
    }
    out
}

fn sanitize_default_effort(raw: Option<&Value>) -> Option<String> {
    let s = raw.and_then(|v| v.as_str())?;
    let next = s.trim().to_ascii_lowercase();
    if (1..=16).contains(&next.len()) && next.bytes().all(|b| b.is_ascii_lowercase()) {
        Some(next)
    } else {
        None
    }
}

fn sanitize_qualified_model(raw: Option<&Value>) -> Option<String> {
    let s = raw.and_then(|v| v.as_str())?.trim();
    let (provider, model) = s.split_once('/')?;
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty()
        || provider.len() > MAX_PROVIDER_ID_LENGTH
        || model.is_empty()
        || model.len() > MAX_MODEL_ID_LENGTH
        || provider
            .chars()
            .any(|c| c.is_whitespace() || c.is_control())
        || model.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    Some(format!("{provider}/{model}"))
}

fn sanitize_sound_field(raw: Option<&Value>, fallback: AlertSound) -> AlertSound {
    raw.and_then(|v| v.as_str())
        .and_then(|s| s.parse::<AlertSound>().ok())
        .unwrap_or(fallback)
}

fn sanitize_sound_alerts(raw: Option<&Value>, defaults: &SoundAlertsConfig) -> SoundAlertsConfig {
    let Some(obj) = raw.and_then(|v| v.as_object()) else {
        return defaults.clone();
    };
    let parsed = SoundAlertsConfig {
        enabled: obj
            .get("enabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.enabled),
        only_when_unfocused: obj
            .get("onlyWhenUnfocused")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.only_when_unfocused),
        blocked: sanitize_sound_field(obj.get("blocked"), defaults.blocked),
        task_done: sanitize_sound_field(obj.get("taskDone"), defaults.task_done),
        run_failed: sanitize_sound_field(obj.get("runFailed"), defaults.run_failed),
        verify_passed: sanitize_sound_field(obj.get("verifyPassed"), defaults.verify_passed),
        verify_failed: sanitize_sound_field(obj.get("verifyFailed"), defaults.verify_failed),
        scheduled: sanitize_sound_field(obj.get("scheduled"), defaults.scheduled),
        terminal_bell: sanitize_sound_field(obj.get("terminalBell"), defaults.terminal_bell),
    };
    if parsed == SoundAlertsConfig::legacy_noisy_defaults() {
        return defaults.clone();
    }
    parsed
}

fn sanitize_companion_port(raw: Option<&Value>, fallback: u16) -> u16 {
    let Some(num) = raw.and_then(|v| v.as_u64()) else {
        return fallback;
    };
    if num == 0 {
        return 0;
    }
    if (1024..=65535).contains(&num) {
        num as u16
    } else {
        fallback
    }
}

/// Normalizes untrusted JSON (e.g. an on-disk `v0.1.80` preferences file) into `AppPreferences`.
pub fn normalize_app_preferences(raw: &Value) -> AppPreferences {
    let defaults = default_app_preferences();
    let Some(input) = raw.as_object() else {
        return defaults;
    };

    let theme = input
        .get("theme")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<ThemeId>().ok())
        .unwrap_or(defaults.theme);

    let companion_bind_mode = match input.get("companionBindMode").and_then(|v| v.as_str()) {
        Some("loopback") => CompanionBindMode::Loopback,
        Some("tailscale") => CompanionBindMode::Tailscale,
        Some("tunnel") => CompanionBindMode::Tunnel,
        _ => defaults.companion_bind_mode,
    };

    AppPreferences {
        theme,
        editor_font_size: clamp_font_size(input.get("editorFontSize"), defaults.editor_font_size),
        terminal_font_size: clamp_font_size(
            input.get("terminalFontSize"),
            defaults.terminal_font_size,
        ),
        font_family: sanitize_font_family(input.get("fontFamily"), &defaults.font_family),
        word_wrap: input
            .get("wordWrap")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.word_wrap),
        minimap: input
            .get("minimap")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.minimap),
        shortcuts: sanitize_shortcut_map(input.get("shortcuts"), &defaults.shortcuts),
        open_projects: sanitize_open_projects(input.get("openProjects")),
        active_project: sanitize_active_project(input.get("activeProject")),
        show_thinking: input
            .get("showThinking")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.show_thinking),
        auto_open_agent_files: input
            .get("autoOpenAgentFiles")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.auto_open_agent_files),
        recent_models: sanitize_recent_models(input.get("recentModels")),
        recent_files: sanitize_recent_files(input.get("recentFiles")),
        default_effort: sanitize_default_effort(input.get("defaultEffort")),
        summary_model: sanitize_qualified_model(input.get("summaryModel")),
        subagent_model: sanitize_qualified_model(input.get("subagentModel")),
        subagent_effort: sanitize_default_effort(input.get("subagentEffort")),
        default_permissions: sanitize_permission_mode(
            input.get("defaultPermissions"),
            defaults.default_permissions,
        ),
        notify_on_blocked: input
            .get("notifyOnBlocked")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.notify_on_blocked),
        notify_on_verify: input
            .get("notifyOnVerify")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.notify_on_verify),
        notify_on_task_done: input
            .get("notifyOnTaskDone")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.notify_on_task_done),
        notify_only_when_unfocused: input
            .get("notifyOnlyWhenUnfocused")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.notify_only_when_unfocused),
        sound_alerts: sanitize_sound_alerts(input.get("soundAlerts"), &defaults.sound_alerts),
        companion_enabled: input
            .get("companionEnabled")
            .and_then(|v| v.as_bool())
            .unwrap_or(defaults.companion_enabled),
        companion_bind_mode,
        companion_port: sanitize_companion_port(
            input.get("companionPort"),
            defaults.companion_port,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_v0_1_80_preferences_fixture() {
        let raw = json!({
            "theme": "atom",
            "editorFontSize": 99,
            "terminalFontSize": 6,
            "fontFamily": "Departure Mono",
            "wordWrap": true,
            "minimap": false,
            "shortcuts": {
                "save": "CmdOrCtrl+S",
                "save-all": "CmdOrCtrl+S",
                "open-folder": "Invalid+Key"
            },
            "openProjects": ["/proj/a", "/proj/a", "/proj/b"],
            "activeProject": "/proj/a",
            "recentModels": [
                {"provider": "anthropic", "model": "claude-sonnet-4-5"},
                {"provider": "bad/prov", "model": "x"}
            ],
            "recentFiles": [
                {"projectId": "p1", "relPath": "src/main.rs"},
                {"projectId": "p1", "relPath": "../etc/passwd"},
                {"projectId": "p1", "relPath": "src\\..\\secret.txt"},
                {"projectId": "p1", "relPath": "src/null\0byte.rs"},
                {"projectId": "p1\0bad", "relPath": "src/a.rs"}
            ],
            "defaultEffort": "HIGH",
            "defaultPermissions": "always",
            "companionEnabled": true,
            "companionBindMode": "tailscale",
            "companionPort": 45000,
            "previewPersistProjects": ["--proj-a--", "bad/key"]
        });

        let prefs = normalize_app_preferences(&raw);
        assert_eq!(prefs.theme, ThemeId::Atom);
        assert_eq!(prefs.editor_font_size, 20);
        assert_eq!(prefs.terminal_font_size, 10);
        assert_eq!(prefs.font_family, "Departure Mono");
        assert!(prefs.word_wrap);
        assert!(!prefs.minimap);
        assert_eq!(
            prefs.shortcuts.get("save").map(String::as_str),
            Some("CmdOrCtrl+S")
        );
        // Duplicate shortcut cleared:
        assert_eq!(
            prefs.shortcuts.get("save-all").map(String::as_str),
            Some("")
        );
        assert_eq!(
            prefs.shortcuts.get("open-folder").map(String::as_str),
            Some("")
        );
        assert_eq!(prefs.open_projects, vec!["/proj/a", "/proj/b"]);
        assert_eq!(prefs.active_project.as_deref(), Some("/proj/a"));
        assert_eq!(prefs.recent_models.len(), 1);
        assert_eq!(prefs.recent_files.len(), 1);
        assert_eq!(prefs.default_effort.as_deref(), Some("high"));
        assert_eq!(prefs.default_permissions, AgentPermissionMode::Always);
        assert!(prefs.companion_enabled);
        assert_eq!(prefs.companion_bind_mode, CompanionBindMode::Tailscale);
        assert_eq!(prefs.companion_port, 45000);

        // Ensure camelCase round-trip serialization succeeds cleanly.
        let json_out = serde_json::to_value(&prefs).unwrap();
        assert_eq!(json_out["theme"], "atom");
        assert_eq!(json_out["editorFontSize"], 20);
        assert_eq!(json_out["companionBindMode"], "tailscale");
        assert_eq!(json_out["soundAlerts"]["enabled"], true);
        assert_eq!(json_out["soundAlerts"]["blocked"], "ping");

        // Tunnel bind mode round-trips cleanly.
        let tunnel_prefs = sanitize_preferences(Some(&serde_json::json!({
            "companionBindMode": "tunnel",
        })));
        assert_eq!(tunnel_prefs.companion_bind_mode, CompanionBindMode::Tunnel);
        assert_eq!(
            serde_json::to_value(&tunnel_prefs).unwrap()["companionBindMode"],
            "tunnel"
        );
    }

    #[test]
    fn normalizes_sound_alerts_with_per_field_fallback_and_round_trip() {
        // Missing soundAlerts falls back cleanly to quiet defaults.
        let missing = normalize_app_preferences(&json!({ "theme": "dark" }));
        assert_eq!(missing.sound_alerts, SoundAlertsConfig::default());
        assert!(missing.sound_alerts.only_when_unfocused);
        assert_eq!(missing.sound_alerts.blocked, AlertSound::Ping);
        assert_eq!(missing.sound_alerts.run_failed, AlertSound::Basso);
        assert_eq!(missing.sound_alerts.task_done, AlertSound::Off);
        assert_eq!(missing.sound_alerts.verify_passed, AlertSound::Off);
        assert_eq!(missing.sound_alerts.verify_failed, AlertSound::Off);
        assert_eq!(missing.sound_alerts.scheduled, AlertSound::Off);
        assert_eq!(missing.sound_alerts.terminal_bell, AlertSound::Off);

        // Exact legacy noisy defaults migrate to quiet defaults.
        let legacy = normalize_app_preferences(&json!({
            "soundAlerts": {
                "enabled": true,
                "onlyWhenUnfocused": false,
                "blocked": "ping",
                "taskDone": "glass",
                "runFailed": "basso",
                "verifyPassed": "hero",
                "verifyFailed": "sosumi",
                "scheduled": "pop",
                "terminalBell": "tink"
            }
        }));
        assert_eq!(legacy.sound_alerts, SoundAlertsConfig::default());

        // Customized config differing from legacy noisy defaults is preserved.
        let customized = normalize_app_preferences(&json!({
            "soundAlerts": {
                "enabled": true,
                "onlyWhenUnfocused": false,
                "blocked": "ping",
                "taskDone": "hero",
                "runFailed": "basso",
                "verifyPassed": "hero",
                "verifyFailed": "sosumi",
                "scheduled": "pop",
                "terminalBell": "off"
            }
        }));
        assert!(!customized.sound_alerts.only_when_unfocused);
        assert_eq!(customized.sound_alerts.task_done, AlertSound::Hero);
        assert_eq!(customized.sound_alerts.terminal_bell, AlertSound::Off);

        // Invalid sound names fall back per field while valid entries survive.
        let partial = normalize_app_preferences(&json!({
            "soundAlerts": {
                "enabled": false,
                "onlyWhenUnfocused": true,
                "blocked": "hero",
                "taskDone": "off",
                "runFailed": "not-a-sound",
                "verifyPassed": "GLASS",
                "verifyFailed": 123,
                "scheduled": "submarine",
                "terminalBell": "basso"
            }
        }));
        assert!(!partial.sound_alerts.enabled);
        assert!(partial.sound_alerts.only_when_unfocused);
        assert_eq!(partial.sound_alerts.blocked, AlertSound::Hero);
        assert_eq!(partial.sound_alerts.task_done, AlertSound::Off);
        assert_eq!(partial.sound_alerts.run_failed, AlertSound::Basso);
        assert_eq!(partial.sound_alerts.verify_passed, AlertSound::Glass);
        assert_eq!(partial.sound_alerts.verify_failed, AlertSound::Off);
        assert_eq!(partial.sound_alerts.scheduled, AlertSound::Submarine);
        assert_eq!(partial.sound_alerts.terminal_bell, AlertSound::Basso);

        let serialized = serde_json::to_value(&partial).unwrap();
        let reparsed = normalize_app_preferences(&serialized);
        assert_eq!(reparsed.sound_alerts, partial.sound_alerts);
    }

    #[test]
    fn normalizes_summary_and_subagent_model_preferences() {
        let valid = normalize_app_preferences(&json!({
            "summaryModel": "  openrouter/meta/muse-ember-1.1  ",
            "subagentModel": "openai-codex/gpt-6.3-astra",
            "subagentEffort": "HIGH"
        }));
        assert_eq!(
            valid.summary_model.as_deref(),
            Some("openrouter/meta/muse-ember-1.1")
        );
        assert_eq!(
            valid.subagent_model.as_deref(),
            Some("openai-codex/gpt-6.3-astra")
        );
        assert_eq!(valid.subagent_effort.as_deref(), Some("high"));

        let out = serde_json::to_value(&valid).unwrap();
        assert_eq!(out["summaryModel"], "openrouter/meta/muse-ember-1.1");
        assert_eq!(out["subagentModel"], "openai-codex/gpt-6.3-astra");
        assert_eq!(out["subagentEffort"], "high");

        let round_trip = normalize_app_preferences(&out);
        assert_eq!(round_trip.summary_model, valid.summary_model);
        assert_eq!(round_trip.subagent_model, valid.subagent_model);
        assert_eq!(round_trip.subagent_effort, valid.subagent_effort);

        for bad in [
            json!("gpt-6-luna"),
            json!("/model"),
            json!("openai/"),
            json!("open ai/model"),
            json!("openai/bad model"),
            json!("openai/bad\nmodel"),
            json!("openai/bad\0model"),
            json!(""),
        ] {
            let p = normalize_app_preferences(&json!({
                "summaryModel": bad,
                "subagentModel": bad,
            }));
            assert_eq!(p.summary_model, None, "expected rejection for {bad}");
            assert_eq!(p.subagent_model, None, "expected rejection for {bad}");
        }
    }
}
