//! TUI application state: transcript folding, two-row status metrics, composer,
//! secret input masking, slash menu state, and inline arrow-key choice overlay.

use std::path::PathBuf;

use selt_shared::permissions::AgentPermissionMode;

use crate::engine::EngineEvent;
use crate::front_matter::FrontMatterDiagnostics;
use crate::models::EffortLevel;
use crate::providers::ProviderId;
use crate::skills::SkillIndexSkill;
use crate::tui::commands::{SlashCommand, filter_slash_commands};
use crate::tui::term::TuiKey;

pub const SECRET_ECHO: &str = "********";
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
    BashApproval { request_id: String, command: String },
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

    pub secret_prompt_for: Option<ProviderId>,
    pub choice: Option<ChoiceOverlay>,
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
            secret_prompt_for: None,
            choice: None,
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

    pub fn matching_slash(&self) -> Vec<&'static SlashCommand> {
        if self.secret_prompt_for.is_some() || self.choice.is_some() {
            return Vec::new();
        }
        filter_slash_commands(&self.composer)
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
                    self.composer = format!("{} ", cmd.name);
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
                }
            }
            TuiKey::Delete => {
                let len = self.composer.chars().count();
                if self.cursor_chars < len {
                    let byte_start = char_to_byte(&self.composer, self.cursor_chars);
                    let byte_end = char_to_byte(&self.composer, self.cursor_chars + 1);
                    self.composer.drain(byte_start..byte_end);
                    self.slash_index = 0;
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
                if !slash_matches.is_empty()
                    && !trimmed.contains(' ')
                    && trimmed != slash_matches[self.slash_index].name
                {
                    let selected = slash_matches[self.slash_index].name.to_string();
                    self.composer.clear();
                    self.cursor_chars = 0;
                    self.slash_index = 0;
                    return TuiAction::RunSlash(selected);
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
    }
}

fn char_to_byte(s: &str, char_idx: usize) -> usize {
    s.char_indices()
        .nth(char_idx)
        .map(|(b, _)| b)
        .unwrap_or(s.len())
}
