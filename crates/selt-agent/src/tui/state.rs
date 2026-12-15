//! TUI application state: transcript folding, two-row status metrics, composer,
//! secret input masking, slash menu state, and inline arrow-key choice overlay.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;

use selt_shared::permissions::AgentPermissionMode;

use crate::catalog::{CatalogModel, ModelInfo, all_catalog_models, filter_catalog_models};
use crate::engine::EngineEvent;
use crate::front_matter::FrontMatterDiagnostics;
use crate::mcp::client::McpServerReport;
use crate::models::EffortLevel;
use crate::providers::ProviderId;
use crate::skills::SkillIndexSkill;
use crate::tui::auth_flow::login_picker_items;
use crate::tui::commands::filter_slash_commands;
use crate::tui::pickers::{
    effort_picker_rows, filter_picker_items, mcp_picker_rows, permission_picker_rows,
    skill_picker_rows,
};
use crate::tui::term::TuiKey;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPickerItem {
    pub name: String,
    pub description: String,
    pub submit: String,
}

pub const SECRET_ECHO: &str = "********";
pub const MAX_QUEUED_PROMPTS: usize = 16;
const MAX_DRAFT_BYTES: usize = 256 * 1024;
const MAX_HISTORY: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    User {
        text: String,
    },
    Thinking {
        text: String,
        expanded: bool,
        manual_override: bool,
        streaming: bool,
    },
    Tool {
        name: String,
        path: Option<String>,
        output: String,
        ok: bool,
        expanded: bool,
    },
    Assistant {
        text: String,
    },
    Meter {
        text: String,
    },
    System {
        text: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChoiceKind {
    Permissions,
    LoginProvider,
    LogoutProvider,
    BashApproval { request_id: String, command: String },
    BangApproval { command: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceItem {
    pub label: String,
    pub value: String,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChoiceOverlay {
    pub kind: ChoiceKind,
    pub prompt: String,
    pub items: Vec<ChoiceItem>,
    pub selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    SubmitPrompt(String),
    RunSlash(String),
    RunBang(String),
    SelectChoice {
        kind: ChoiceKind,
        value: String,
    },
    SubmitSecret {
        provider: ProviderId,
        secret: String,
    },
    CancelChoice {
        kind: ChoiceKind,
    },
    Interrupt,
    Exit,
}

#[derive(Debug, Clone)]
pub struct TuiSessionConfig {
    pub provider: Option<ProviderId>,
    pub model: String,
    pub cwd: PathBuf,
    pub effort: EffortLevel,
    pub context_window: u64,
    pub permission_mode: AgentPermissionMode,
    pub plan_mode: bool,
    pub diagnostics: FrontMatterDiagnostics,
    pub skills: Vec<SkillIndexSkill>,
}

pub struct TuiApp {
    pub provider: Option<ProviderId>,
    pub model: String,
    pub cwd: PathBuf,
    pub effort: EffortLevel,
    pub context_window: u64,
    pub permission_mode: AgentPermissionMode,
    pub plan_mode: bool,
    pub diagnostics: FrontMatterDiagnostics,
    pub skills: Vec<SkillIndexSkill>,

    pub entries: Vec<TranscriptEntry>,
    pub thinking_visible: bool,
    pub scroll_lines: usize,
    pub follow: bool,

    pub composer: String,
    pub cursor_chars: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub draft_backup: String,
    pub slash_index: usize,
    pub picker_suppressed: bool,

    pub secret_prompt_for: Option<ProviderId>,
    pub choice: Option<ChoiceOverlay>,
    pub catalogs: BTreeMap<ProviderId, Vec<ModelInfo>>,
    pub mcp_reports: Vec<McpServerReport>,
    pub queued_prompts: VecDeque<String>,
    pub single_turn_plan: bool,
    pub busy: bool,
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_share: Option<f64>,
    pub estimated_context_tokens: u64,
    pub last_call_cost_usd: Option<f64>,
    pub spin_tick: usize,
}

impl TuiApp {
    pub fn new(cfg: TuiSessionConfig) -> Self {
        Self {
            provider: cfg.provider,
            model: cfg.model,
            cwd: cfg.cwd,
            effort: cfg.effort,
            context_window: cfg.context_window,
            permission_mode: cfg.permission_mode,
            plan_mode: cfg.plan_mode,
            diagnostics: cfg.diagnostics,
            skills: cfg.skills,
            entries: Vec::new(),
            thinking_visible: true,
            scroll_lines: 0,
            follow: true,
            composer: String::new(),
            cursor_chars: 0,
            history: Vec::new(),
            history_idx: None,
            draft_backup: String::new(),
            slash_index: 0,
            picker_suppressed: false,
            secret_prompt_for: None,
            choice: None,
            catalogs: BTreeMap::new(),
            mcp_reports: Vec::new(),
            queued_prompts: VecDeque::new(),
            single_turn_plan: false,
            busy: false,
            tokens_in: 0,
            tokens_out: 0,
            cache_share: None,
            estimated_context_tokens: 0,
            last_call_cost_usd: None,
            spin_tick: 0,
        }
    }

    pub fn push_system(&mut self, text: impl Into<String>, is_error: bool) {
        self.entries.push(TranscriptEntry::System {
            text: text.into(),
            is_error,
        });
        self.follow = true;
    }

    pub fn push_user(&mut self, text: impl Into<String>) {
        let t = text.into();
        self.entries.push(TranscriptEntry::User { text: t });
        self.follow = true;
    }

    pub fn all_catalog_models(&self) -> Vec<CatalogModel> {
        all_catalog_models(&self.catalogs)
    }

    fn catalog_model_rows(&self, models: Vec<CatalogModel>) -> Vec<SlashPickerItem> {
        let active = self
            .provider
            .map(|p| format!("{}/{}", p.as_str(), self.model));
        models
            .into_iter()
            .map(|m| {
                let full = format!("{}/{}", m.provider.as_str(), m.id);
                let base = match m.name {
                    Some(name) if name != m.id => name,
                    _ => m.provider.as_str().to_string(),
                };
                let description = if active.as_deref() == Some(full.as_str()) {
                    format!("{base} (active)")
                } else {
                    base
                };
                SlashPickerItem {
                    submit: format!("/model {full}"),
                    name: full,
                    description,
                }
            })
            .collect()
    }

    pub fn model_picker_rows(&self) -> Vec<SlashPickerItem> {
        self.catalog_model_rows(self.all_catalog_models())
    }

    pub fn open_model_picker(&mut self, query: &str) {
        let q = query.trim();
        self.composer = if q.is_empty() {
            "/models ".to_string()
        } else {
            format!("/models {q}")
        };
        self.cursor_chars = self.composer.chars().count();
        self.picker_suppressed = false;
        let rows = self.matching_slash();
        let active = self
            .provider
            .map(|p| format!("{}/{}", p.as_str(), self.model));
        self.slash_index = active
            .as_deref()
            .and_then(|cur| rows.iter().position(|r| r.name == cur))
            .unwrap_or(0);
    }

    pub fn enqueue_prompt(&mut self, prompt: String) -> Result<usize, &'static str> {
        if self.queued_prompts.len() >= MAX_QUEUED_PROMPTS {
            return Err("prompt queue full");
        }
        self.queued_prompts.push_back(prompt);
        Ok(self.queued_prompts.len())
    }

    pub fn dequeue_prompt(&mut self) -> Option<String> {
        self.queued_prompts.pop_front()
    }

    pub fn effort_picker_rows(&self) -> Vec<SlashPickerItem> {
        effort_picker_rows(self.provider, &self.model, &self.catalogs)
    }

    pub fn matching_slash(&self) -> Vec<SlashPickerItem> {
        if self.secret_prompt_for.is_some() || self.choice.is_some() || self.picker_suppressed {
            return Vec::new();
        }
        let trimmed = self.composer.trim_start();
        if !trimmed.starts_with('/') {
            return Vec::new();
        }
        let model_query = if trimmed == "/model" || trimmed == "/models" {
            Some("")
        } else if let Some(after) = trimmed.strip_prefix("/models ") {
            let rest = after.trim();
            let first = rest.split_whitespace().next().unwrap_or("");
            if matches!(first, "refresh" | "reload") {
                return Vec::new();
            }
            Some(rest)
        } else {
            trimmed.strip_prefix("/model ").map(str::trim)
        };
        if let Some(rest) = model_query {
            let catalog = self.all_catalog_models();
            if !catalog.is_empty() {
                let models = if rest.is_empty() {
                    catalog
                } else {
                    filter_catalog_models(&catalog, rest)
                };
                return self.catalog_model_rows(models);
            }
        }
        if let Some(after) = trimmed
            .strip_prefix("/login ")
            .or_else(|| trimmed.strip_prefix("/logout "))
        {
            let head = if trimmed.starts_with("/login ") {
                "/login"
            } else {
                "/logout"
            };
            return filter_picker_items(&login_picker_items(head), after.trim());
        }
        if let Some(after) = trimmed.strip_prefix("/effort ") {
            return filter_picker_items(&self.effort_picker_rows(), after.trim());
        }
        if let Some(after) = trimmed.strip_prefix("/permissions ") {
            return filter_picker_items(&permission_picker_rows(), after.trim());
        }
        if let Some(after) = trimmed.strip_prefix("/skills ") {
            return filter_picker_items(&skill_picker_rows(&self.skills), after.trim());
        }
        if let Some(after) = trimmed.strip_prefix("/mcp ") {
            return filter_picker_items(&mcp_picker_rows(), after.trim());
        }
        filter_slash_commands(&self.composer)
            .into_iter()
            .map(|c| SlashPickerItem {
                name: c.name.to_string(),
                description: c.description.to_string(),
                submit: c.name.to_string(),
            })
            .collect()
    }

    pub fn composer_display(&self) -> String {
        if self.secret_prompt_for.is_some() {
            if self.composer.is_empty() {
                String::new()
            } else {
                SECRET_ECHO.to_string()
            }
        } else {
            self.composer.clone()
        }
    }

    pub fn collapse_streaming_thinking(&mut self) {
        for entry in &mut self.entries {
            if let TranscriptEntry::Thinking {
                expanded,
                manual_override,
                streaming,
                ..
            } = entry
                && *streaming
            {
                *streaming = false;
                if !*manual_override {
                    *expanded = false;
                }
            }
        }
    }

    /// Fold/unfold the most recent thinking or tool entry in the transcript.
    pub fn toggle_latest_foldable(&mut self) -> bool {
        for entry in self.entries.iter_mut().rev() {
            match entry {
                TranscriptEntry::Thinking {
                    expanded,
                    manual_override,
                    ..
                } => {
                    *expanded = !*expanded;
                    *manual_override = true;
                    return true;
                }
                TranscriptEntry::Tool { expanded, .. } => {
                    *expanded = !*expanded;
                    return true;
                }
                _ => {}
            }
        }
        false
    }

    pub fn apply_engine_event(&mut self, ev: &EngineEvent) {
        match ev {
            EngineEvent::ThinkingDelta(delta) => {
                if let Some(TranscriptEntry::Thinking { text, .. }) = self.entries.last_mut() {
                    text.push_str(delta);
                } else {
                    self.entries.push(TranscriptEntry::Thinking {
                        text: delta.clone(),
                        expanded: true,
                        manual_override: false,
                        streaming: true,
                    });
                }
            }
            EngineEvent::TextDelta(delta) => {
                self.collapse_streaming_thinking();
                if let Some(TranscriptEntry::Assistant { text }) = self.entries.last_mut() {
                    text.push_str(delta);
                } else {
                    self.entries.push(TranscriptEntry::Assistant {
                        text: delta.clone(),
                    });
                }
            }
            EngineEvent::ToolStart { name, path } => {
                self.collapse_streaming_thinking();
                self.entries.push(TranscriptEntry::Tool {
                    name: name.clone(),
                    path: path.clone(),
                    output: "running...".to_string(),
                    ok: true,
                    expanded: false,
                });
            }
            EngineEvent::ToolEnd { name, ok, entry_id } => {
                for entry in self.entries.iter_mut().rev() {
                    if let TranscriptEntry::Tool {
                        name: en,
                        ok: e_ok,
                        output,
                        ..
                    } = entry
                        && en == name
                        && output == "running..."
                    {
                        *e_ok = *ok;
                        *output = format!(
                            "{} (seq {})",
                            if *ok { "completed" } else { "failed" },
                            entry_id
                        );
                        break;
                    }
                }
            }
            EngineEvent::Meter(text) => {
                self.entries
                    .push(TranscriptEntry::Meter { text: text.clone() });
            }
            EngineEvent::StallRecovery(msg) => {
                self.push_system(msg.clone(), true);
            }
        }
        self.follow = true;
    }

    /// Process one decoded `TuiKey` and return any host/engine command to perform.
    pub fn handle_key(&mut self, key: TuiKey) -> TuiAction {
        match key {
            TuiKey::CtrlC => {
                if self.secret_prompt_for.is_some() {
                    self.secret_prompt_for = None;
                    self.composer.clear();
                    self.cursor_chars = 0;
                    self.push_system("Cancelled secret entry.", false);
                    return TuiAction::None;
                }
                if let Some(choice) = self.choice.take() {
                    return TuiAction::CancelChoice { kind: choice.kind };
                }
                if self.busy {
                    return TuiAction::Interrupt;
                }
                if !self.composer.is_empty() {
                    self.composer.clear();
                    self.cursor_chars = 0;
                    self.picker_suppressed = false;
                    return TuiAction::None;
                }
                return TuiAction::Exit;
            }
            TuiKey::CtrlD => {
                if self.composer.is_empty() && !self.busy {
                    return TuiAction::Exit;
                }
                return TuiAction::None;
            }
            TuiKey::ToggleThinking => {
                self.thinking_visible = !self.thinking_visible;
                self.push_system(
                    if self.thinking_visible {
                        "Thinking blocks shown."
                    } else {
                        "Thinking blocks hidden."
                    },
                    false,
                );
                return TuiAction::None;
            }
            TuiKey::PageUp => {
                self.follow = false;
                self.scroll_lines = self.scroll_lines.saturating_add(8);
                return TuiAction::None;
            }
            TuiKey::PageDown => {
                self.scroll_lines = self.scroll_lines.saturating_sub(8);
                if self.scroll_lines == 0 {
                    self.follow = true;
                }
                return TuiAction::None;
            }
            TuiKey::ModelPicker => {
                if self.secret_prompt_for.is_some() || self.choice.is_some() {
                    return TuiAction::None;
                }
                let rows = self.model_picker_rows();
                if rows.is_empty() {
                    return TuiAction::RunSlash("/models".to_string());
                }
                self.composer = "/model ".to_string();
                self.cursor_chars = self.composer.chars().count();
                self.picker_suppressed = false;
                let current_name = self
                    .provider
                    .map(|p| format!("{}/{}", p.as_str(), self.model));
                self.slash_index = current_name
                    .and_then(|cur| rows.iter().position(|r| r.name == cur))
                    .unwrap_or(0);
                return TuiAction::None;
            }
            _ => {}
        }

        // Inline choice picker intercepts arrows, Enter, and Esc.
        if self.choice.is_some() {
            return self.handle_choice_key(key);
        }

        let slash_matches = self.matching_slash();
        match key {
            TuiKey::Up => {
                if !slash_matches.is_empty() {
                    self.slash_index = if self.slash_index == 0 {
                        slash_matches.len() - 1
                    } else {
                        self.slash_index - 1
                    };
                } else if !self.history.is_empty() {
                    match self.history_idx {
                        None => {
                            self.draft_backup = self.composer.clone();
                            self.history_idx = Some(self.history.len() - 1);
                        }
                        Some(i) if i > 0 => self.history_idx = Some(i - 1),
                        _ => {}
                    }
                    if let Some(i) = self.history_idx {
                        self.composer = self.history[i].clone();
                        self.cursor_chars = self.composer.chars().count();
                    }
                }
            }
            TuiKey::Down => {
                if !slash_matches.is_empty() {
                    self.slash_index = (self.slash_index + 1) % slash_matches.len();
                } else if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        self.history_idx = Some(i + 1);
                        self.composer = self.history[i + 1].clone();
                    } else {
                        self.history_idx = None;
                        self.composer = std::mem::take(&mut self.draft_backup);
                    }
                    self.cursor_chars = self.composer.chars().count();
                }
            }
            TuiKey::Tab => {
                if let Some(cmd) = slash_matches.get(self.slash_index) {
                    if cmd.submit != cmd.name {
                        self.composer = cmd.submit.clone();
                    } else {
                        self.composer = format!("{} ", cmd.name);
                    }
                    self.cursor_chars = self.composer.chars().count();
                    self.slash_index = 0;
                }
            }
            TuiKey::Esc => {
                self.slash_index = 0;
                if self.secret_prompt_for.is_some() {
                    self.secret_prompt_for = None;
                    self.composer.clear();
                    self.cursor_chars = 0;
                    self.picker_suppressed = false;
                } else if !slash_matches.is_empty() {
                    self.picker_suppressed = true;
                }
            }
            TuiKey::Left => {
                self.cursor_chars = self.cursor_chars.saturating_sub(1);
            }
            TuiKey::Right => {
                let len = self.composer.chars().count();
                self.cursor_chars = (self.cursor_chars + 1).min(len);
            }
            TuiKey::Home => self.cursor_chars = 0,
            TuiKey::End => self.cursor_chars = self.composer.chars().count(),
            TuiKey::Backspace => {
                if self.cursor_chars > 0 {
                    let byte_end = char_to_byte(&self.composer, self.cursor_chars);
                    let byte_start = char_to_byte(&self.composer, self.cursor_chars - 1);
                    self.composer.drain(byte_start..byte_end);
                    self.cursor_chars -= 1;
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                }
            }
            TuiKey::Delete => {
                let len = self.composer.chars().count();
                if self.cursor_chars < len {
                    let byte_start = char_to_byte(&self.composer, self.cursor_chars);
                    let byte_end = char_to_byte(&self.composer, self.cursor_chars + 1);
                    self.composer.drain(byte_start..byte_end);
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                }
            }
            TuiKey::Char(ch) => self.insert_str(&ch.to_string()),
            TuiKey::Paste(text) => {
                let single_line = text.replace("\r\n", "\n");
                self.insert_str(&single_line);
            }
            TuiKey::Enter => {
                if let Some(provider) = self.secret_prompt_for.take() {
                    let secret = std::mem::take(&mut self.composer);
                    self.cursor_chars = 0;
                    self.push_user(SECRET_ECHO);
                    return TuiAction::SubmitSecret { provider, secret };
                }

                let trimmed = self.composer.trim().to_string();
                if trimmed.is_empty() {
                    self.toggle_latest_foldable();
                    return TuiAction::None;
                }
                if !slash_matches.is_empty() {
                    let selected = slash_matches
                        .get(self.slash_index)
                        .unwrap_or(&slash_matches[0]);
                    if matches!(selected.submit.as_str(), "/models" | "/model")
                        && trimmed != selected.name
                        && !self.all_catalog_models().is_empty()
                    {
                        self.open_model_picker("");
                        return TuiAction::None;
                    }
                    let picking_sub = selected.submit != selected.name;
                    if picking_sub || (!trimmed.contains(' ') && trimmed != selected.name) {
                        let cmd = selected.submit.clone();
                        self.composer.clear();
                        self.cursor_chars = 0;
                        self.slash_index = 0;
                        self.picker_suppressed = false;
                        return TuiAction::RunSlash(cmd);
                    }
                }

                let line = std::mem::take(&mut self.composer);
                self.cursor_chars = 0;
                self.history_idx = None;
                self.slash_index = 0;
                if self.history.last() != Some(&line) {
                    self.history.push(line.clone());
                    if self.history.len() > MAX_HISTORY {
                        self.history.remove(0);
                    }
                }
                if trimmed.starts_with('/') {
                    return TuiAction::RunSlash(trimmed);
                }
                if let Some(cmd) = crate::tui::commands::parse_bang_command(&line) {
                    return TuiAction::RunBang(cmd.to_string());
                }
                return TuiAction::SubmitPrompt(line);
            }
            _ => {}
        }
        TuiAction::None
    }

    fn handle_choice_key(&mut self, key: TuiKey) -> TuiAction {
        let Some(choice) = self.choice.as_mut() else {
            return TuiAction::None;
        };
        match key {
            TuiKey::Up => {
                choice.selected = if choice.selected == 0 {
                    choice.items.len().saturating_sub(1)
                } else {
                    choice.selected - 1
                };
                TuiAction::None
            }
            TuiKey::Down => {
                if !choice.items.is_empty() {
                    choice.selected = (choice.selected + 1) % choice.items.len();
                }
                TuiAction::None
            }
            TuiKey::Esc => {
                let taken = self.choice.take().unwrap();
                TuiAction::CancelChoice { kind: taken.kind }
            }
            TuiKey::Enter => {
                let taken = self.choice.take().unwrap();
                let value = taken
                    .items
                    .get(taken.selected)
                    .map(|i| i.value.clone())
                    .unwrap_or_default();
                TuiAction::SelectChoice {
                    kind: taken.kind,
                    value,
                }
            }
            _ => TuiAction::None,
        }
    }

    fn insert_str(&mut self, text: &str) {
        if self.composer.len().saturating_add(text.len()) > MAX_DRAFT_BYTES {
            return;
        }
        let byte_idx = char_to_byte(&self.composer, self.cursor_chars);
        self.composer.insert_str(byte_idx, text);
        self.cursor_chars += text.chars().count();
        self.slash_index = 0;
        self.picker_suppressed = false;
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}
