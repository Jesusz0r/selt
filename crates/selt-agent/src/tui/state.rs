//! TUI application state: transcript folding, two-row status metrics, composer,
//! secret input masking, slash menu state, and inline arrow-key choice overlay.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;

use selt_shared::permissions::AgentPermissionMode;

use crate::catalog::{CatalogModel, ModelInfo, all_catalog_models};
use crate::engine::EngineEvent;
use crate::front_matter::FrontMatterDiagnostics;
use crate::host_images::AttachedImage;
use crate::mcp::client::McpServerReport;
use crate::models::EffortLevel;
use crate::providers::ProviderId;
use crate::skills::SkillIndexSkill;
use crate::tui::composer::{
    char_to_byte, delete_word_left, delete_word_right, kill_to_line_end, kill_to_line_start,
    line_end, line_start, move_vertical, word_left, word_right,
};
use crate::tui::interactions::ReverseSearchState;
use crate::tui::pickers::{
    catalog_model_rows, effort_picker_rows, handle_choice_key, matching_picker_items,
};
use crate::tui::render::TranscriptRenderCache;
use crate::tui::selection::{
    TranscriptPos, TranscriptSelection, TranscriptSelectionMode, TranscriptViewportMeta,
    extract_selected_text_with_wraps,
};
use crate::tui::subagents_overlay::{
    InspectorDetailTarget, SubagentInspectorState, handle_subagent_inspector_key,
};
use crate::tui::term::TuiKey;
use crate::tui::text::{
    filter_tagged_files, index_project_files, normalize_paste_text, parse_meter_input_tokens,
};

#[derive(Debug, Default)]
pub(crate) enum FileIndexState {
    #[default]
    Unprimed,
    Loading,
    Ready(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPickerItem {
    pub name: String,
    pub description: String,
    pub submit: String,
    pub cursor_chars: Option<usize>,
}

impl SlashPickerItem {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        submit: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            description: description.into(),
            submit: submit.into(),
            cursor_chars: None,
        }
    }
}

pub const SECRET_ECHO: &str = "********";
pub const MAX_QUEUED_PROMPTS: usize = 16;
pub const MAX_TRANSCRIPT_ENTRIES: usize = 2_000;
const MAX_DRAFT_BYTES: usize = 256 * 1024;
const MAX_HISTORY: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionMessageDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptEntry {
    User {
        text: String,
    },
    Thinking {
        entry_id: u64,
        text: String,
        expanded: bool,
        manual_override: bool,
        streaming: bool,
    },
    Tool {
        entry_id: u64,
        call_id: Option<String>,
        name: String,
        path: Option<String>,
        output: String,
        ok: bool,
        expanded: bool,
    },
    SessionMessage {
        entry_id: u64,
        direction: SessionMessageDirection,
        header: String,
        body: String,
        expanded: bool,
    },
    Assistant {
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
    PollPendingImages,
    CopyClipboard(String),
    RefreshSubagentList,
    LoadSubagentDetail(InspectorDetailTarget),
    StopInspectable(InspectorDetailTarget),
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
    pub session_title: Option<String>,
    pub session_title_custom: bool,

    pub entries: Vec<TranscriptEntry>,
    pub thinking_visible: bool,
    pub scroll_top: Cell<usize>,
    pub follow: Cell<bool>,
    pub transcript_selection: Option<TranscriptSelection>,
    pub transcript_viewport: Cell<TranscriptViewportMeta>,

    pub composer: String,
    pub cursor_chars: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    pub draft_backup: String,
    pub slash_index: usize,
    pub picker_suppressed: bool,

    pub secret_prompt_for: Option<ProviderId>,
    pub choice: Option<ChoiceOverlay>,
    pub choice_draft: Option<(String, usize)>,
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
    pub session_usage: selt_shared::usage::UsageTotals,
    pub delegated_workers: usize,
    pub spin_tick: usize,
    pub active_subagents: usize,
    pub active_bg_jobs: usize,
    pub attached_images: Vec<AttachedImage>,
    pub reverse_search: Option<ReverseSearchState>,
    pub subagent_inspector: Option<SubagentInspectorState>,
    pub(crate) next_entry_id: u64,
    pub(crate) file_index: RefCell<FileIndexState>,
    pub(crate) render_cache: RefCell<TranscriptRenderCache>,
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
            session_title: None,
            session_title_custom: false,
            entries: Vec::new(),
            thinking_visible: true,
            scroll_top: Cell::new(0),
            follow: Cell::new(true),
            transcript_selection: None,
            transcript_viewport: Cell::new(TranscriptViewportMeta::default()),
            composer: String::new(),
            cursor_chars: 0,
            history: Vec::new(),
            history_idx: None,
            draft_backup: String::new(),
            slash_index: 0,
            picker_suppressed: false,
            secret_prompt_for: None,
            choice: None,
            choice_draft: None,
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
            session_usage: selt_shared::usage::UsageTotals::default(),
            delegated_workers: 0,
            spin_tick: 0,
            active_subagents: 0,
            active_bg_jobs: 0,
            attached_images: Vec::new(),
            reverse_search: None,
            subagent_inspector: None,
            next_entry_id: 1,
            file_index: RefCell::new(FileIndexState::Unprimed),
            render_cache: RefCell::new(TranscriptRenderCache::default()),
        }
    }

    pub(crate) fn set_file_index_loading(&self) {
        let mut idx = self.file_index.borrow_mut();
        if matches!(*idx, FileIndexState::Unprimed) {
            *idx = FileIndexState::Loading;
        }
    }

    pub(crate) fn set_file_index(&self, files: Vec<String>) {
        *self.file_index.borrow_mut() = FileIndexState::Ready(files);
    }

    pub(crate) fn tagged_files_matching(&self, query: &str, limit: usize) -> Vec<String> {
        let mut idx = self.file_index.borrow_mut();
        match &*idx {
            FileIndexState::Ready(files) => filter_tagged_files(files, query, limit),
            FileIndexState::Loading => Vec::new(),
            FileIndexState::Unprimed => {
                let files = index_project_files(&self.cwd);
                let out = filter_tagged_files(&files, query, limit);
                *idx = FileIndexState::Ready(files);
                out
            }
        }
    }

    pub fn push_system(&mut self, text: impl Into<String>, is_error: bool) {
        self.entries.push(TranscriptEntry::System {
            text: text.into(),
            is_error,
        });
    }

    pub fn push_user(&mut self, text: impl Into<String>) {
        let t = text.into();
        self.entries.push(TranscriptEntry::User { text: t });
    }

    pub fn push_incoming_session_message(
        &mut self,
        msg: &selt_shared::session_inbox::SessionInboxMessage,
    ) {
        let entry_id = self.alloc_entry_id();
        self.entries.push(TranscriptEntry::SessionMessage {
            entry_id,
            direction: SessionMessageDirection::Incoming,
            header: selt_shared::session_inbox::format_inbox_card_header(msg),
            body: msg.body.clone(),
            expanded: false,
        });
        self.cap_transcript();
    }

    pub fn scroll_to_bottom(&mut self) {
        self.follow.set(true);
        let mut vp = self.transcript_viewport.get();
        if vp.width > 0 {
            vp.total =
                self.render_cache
                    .borrow_mut()
                    .sync(&self.entries, vp.width, self.thinking_visible);
        } else if self.entries.is_empty() {
            vp.total = 0;
        }
        let max_top = vp.max_scroll();
        self.scroll_top.set(max_top);
        vp.start = max_top;
        self.transcript_viewport.set(vp);
    }

    pub fn scroll_lines_from_bottom(&self) -> usize {
        if self.follow.get() {
            return 0;
        }
        let vp = self.transcript_viewport.get();
        let max_top = vp.max_scroll();
        max_top.saturating_sub(self.scroll_top.get().min(max_top))
    }

    pub fn all_catalog_models(&self) -> Vec<CatalogModel> {
        all_catalog_models(&self.catalogs)
    }

    pub fn model_picker_rows(&self) -> Vec<SlashPickerItem> {
        catalog_model_rows(self.provider, &self.model, self.all_catalog_models())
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

    pub fn has_queued_prompts(&self) -> bool {
        !self.queued_prompts.is_empty()
    }

    pub fn effort_picker_rows(&self) -> Vec<SlashPickerItem> {
        effort_picker_rows(self.provider, &self.model, &self.catalogs)
    }

    pub fn matching_slash(&self) -> Vec<SlashPickerItem> {
        matching_picker_items(self)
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

    /// Open a choice overlay while preserving any in-progress composer draft.
    /// Closes the full-screen inspector first so incoming approval prompts never deadlock hidden.
    pub fn open_choice(&mut self, overlay: ChoiceOverlay) {
        if self.subagent_inspector.is_some() {
            crate::tui::subagents_overlay::close_subagent_inspector(self);
        }
        if self.choice.is_none() && !self.composer.is_empty() {
            self.choice_draft = Some((std::mem::take(&mut self.composer), self.cursor_chars));
            self.cursor_chars = 0;
        }
        self.choice = Some(overlay);
    }

    pub(crate) fn restore_choice_draft(&mut self) {
        if let Some((draft, cur)) = self.choice_draft.take()
            && self.composer.is_empty()
        {
            self.composer = draft;
            self.cursor_chars = cur.min(self.composer.chars().count());
        }
    }

    /// Open the interactive subagent & child CLI session inspector while preserving composer draft.
    pub fn open_subagent_inspector(&mut self) -> TuiAction {
        if self.subagent_inspector.is_some() {
            return TuiAction::RefreshSubagentList;
        }
        let saved_composer = std::mem::take(&mut self.composer);
        let saved_cursor = self.cursor_chars;
        self.cursor_chars = 0;
        self.reverse_search = None;
        self.subagent_inspector = Some(SubagentInspectorState::open_new(
            saved_composer,
            saved_cursor,
        ));
        TuiAction::RefreshSubagentList
    }

    fn cap_transcript(&mut self) {
        if self.entries.len() > MAX_TRANSCRIPT_ENTRIES {
            let excess = self.entries.len() - MAX_TRANSCRIPT_ENTRIES;
            self.entries.drain(..excess);
            let dropped_lines = self.render_cache.borrow_mut().drain_front(excess);
            if dropped_lines > 0 {
                let mut vp = self.transcript_viewport.get();
                vp.total = vp.total.saturating_sub(dropped_lines);
                if !self.follow.get() {
                    let next_top = self.scroll_top.get().saturating_sub(dropped_lines);
                    self.scroll_top.set(next_top);
                    vp.start = next_top;
                } else {
                    let max_top = vp.max_scroll();
                    self.scroll_top.set(max_top);
                    vp.start = max_top;
                }
                self.transcript_viewport.set(vp);
            }
            self.transcript_selection = None;
        }
    }

    fn find_tool_entry_index(&self, call_id: &str, name: &str) -> Option<usize> {
        if !call_id.is_empty() {
            let by_id = self.entries.iter().rposition(
                |e| matches!(e, TranscriptEntry::Tool { call_id: Some(cid), .. } if cid == call_id),
            );
            if by_id.is_some() {
                return by_id;
            }
        }
        self.entries
            .iter()
            .rposition(|e| matches!(e, TranscriptEntry::Tool { name: en, .. } if en == name))
    }

    pub fn apply_engine_event(&mut self, ev: &EngineEvent) {
        match ev {
            EngineEvent::ThinkingDelta(delta) => {
                if delta.is_empty() {
                    return;
                }
                if let Some(TranscriptEntry::Thinking {
                    text,
                    streaming: true,
                    ..
                }) = self.entries.last_mut()
                {
                    text.push_str(delta);
                    let last_idx = self.entries.len() - 1;
                    self.render_cache.borrow_mut().invalidate_entry(last_idx);
                } else {
                    let entry_id = self.alloc_entry_id();
                    self.entries.push(TranscriptEntry::Thinking {
                        entry_id,
                        text: delta.clone(),
                        expanded: true,
                        manual_override: false,
                        streaming: true,
                    });
                }
            }
            EngineEvent::TextDelta(delta) => {
                if delta.is_empty() {
                    return;
                }
                self.collapse_streaming_thinking();
                if let Some(TranscriptEntry::Assistant { text }) = self.entries.last_mut() {
                    text.push_str(delta);
                    let last_idx = self.entries.len() - 1;
                    self.render_cache.borrow_mut().invalidate_entry(last_idx);
                } else {
                    self.entries.push(TranscriptEntry::Assistant {
                        text: delta.clone(),
                    });
                }
            }
            EngineEvent::ToolStart {
                call_id,
                name,
                path,
            } => {
                self.collapse_streaming_thinking();
                let entry_id = self.alloc_entry_id();
                self.entries.push(TranscriptEntry::Tool {
                    entry_id,
                    call_id: (!call_id.is_empty()).then(|| call_id.clone()),
                    name: name.clone(),
                    path: path.clone(),
                    output: "running...".to_string(),
                    ok: true,
                    expanded: false,
                });
            }
            EngineEvent::ToolProgress {
                call_id,
                name,
                output: live_out,
            } => {
                if let Some(i) = self.find_tool_entry_index(call_id, name)
                    && let TranscriptEntry::Tool { output, .. } = &mut self.entries[i]
                {
                    *output = live_out.clone();
                    self.render_cache.borrow_mut().invalidate_entry(i);
                }
            }
            EngineEvent::ToolEnd {
                call_id,
                name,
                ok,
                entry_id,
                output: tool_out,
            } => {
                let formatted = if tool_out.trim().is_empty() {
                    format!(
                        "{} (seq {})",
                        if *ok { "completed" } else { "failed" },
                        entry_id
                    )
                } else {
                    tool_out.clone()
                };
                if let Some(i) = self.find_tool_entry_index(call_id, name)
                    && let TranscriptEntry::Tool {
                        ok: e_ok, output, ..
                    } = &mut self.entries[i]
                {
                    *e_ok = *ok;
                    *output = formatted;
                    self.render_cache.borrow_mut().invalidate_entry(i);
                }
            }
            EngineEvent::SessionMessageSent {
                call_id,
                header,
                body,
            } => {
                let idx = if !call_id.is_empty() {
                    self.entries.iter().rposition(|e| {
                        matches!(e, TranscriptEntry::Tool { call_id: Some(cid), .. } if cid == call_id)
                    })
                } else {
                    None
                }
                .or_else(|| {
                    self.entries.iter().rposition(|e| {
                        matches!(
                            e,
                            TranscriptEntry::Tool {
                                call_id: None,
                                name,
                                ok: true,
                                ..
                            } if name == "sessions"
                        )
                    })
                });
                if let Some(i) = idx
                    && let TranscriptEntry::Tool { entry_id, .. } = &self.entries[i]
                {
                    let preserved_id = *entry_id;
                    self.entries[i] = TranscriptEntry::SessionMessage {
                        entry_id: preserved_id,
                        direction: SessionMessageDirection::Outgoing,
                        header: header.clone(),
                        body: body.clone(),
                        expanded: false,
                    };
                    self.render_cache.borrow_mut().invalidate_entry(i);
                } else {
                    let entry_id = self.alloc_entry_id();
                    self.entries.push(TranscriptEntry::SessionMessage {
                        entry_id,
                        direction: SessionMessageDirection::Outgoing,
                        header: header.clone(),
                        body: body.clone(),
                        expanded: false,
                    });
                }
            }
            EngineEvent::Meter(text) => {
                if let Some(in_tok) = parse_meter_input_tokens(text) {
                    self.estimated_context_tokens = in_tok;
                }
            }
            EngineEvent::StallRecovery(msg) => {
                self.push_system(msg.clone(), true);
            }
            EngineEvent::SubagentCount(n) => {
                self.active_subagents = *n;
            }
            EngineEvent::SubagentProgress(line) => {
                self.push_system(format!("↳ {line}"), false);
            }
        }
        self.cap_transcript();
    }

    /// Process one decoded `TuiKey` and return any host/engine command to perform.
    pub fn handle_key(&mut self, key: TuiKey) -> TuiAction {
        // Host state-sync events that stay valid even while overlays are open.
        match &key {
            TuiKey::HostSetThinking(visible) => {
                self.thinking_visible = *visible;
                self.transcript_selection = None;
                return TuiAction::None;
            }
            TuiKey::HostRefresh => {
                return TuiAction::PollPendingImages;
            }
            _ => {}
        }

        // Subagent, background command & child CLI inspector captures all input and prevents
        // mouse/selection/fold host events from mutating or copying the hidden main transcript.
        if self.subagent_inspector.is_some() {
            return handle_subagent_inspector_key(self, key);
        }

        // Non-composer host protocol and scroll events must never clobber reverse-i-search.
        match &key {
            TuiKey::HostToggleFold(id) => {
                let id = id.clone();
                self.toggle_fold_by_id(&id);
                self.transcript_selection = None;
                return TuiAction::None;
            }
            TuiKey::HostSelectStart { row, col, clicks } => {
                let vp = self.transcript_viewport.get();
                if self.entries.is_empty() || vp.total == 0 || *row >= vp.height {
                    self.transcript_selection = None;
                    return TuiAction::None;
                }
                if let Some(pos) = vp.clamp_viewport_pos(*row, *col) {
                    let mode = match *clicks {
                        2 => TranscriptSelectionMode::Word,
                        3.. => TranscriptSelectionMode::Line,
                        _ => TranscriptSelectionMode::Char,
                    };
                    self.transcript_selection = Some(TranscriptSelection {
                        anchor: pos,
                        focus: pos,
                        mode,
                        width: vp.width.max(24),
                    });
                }
                return TuiAction::None;
            }
            TuiKey::HostSelectUpdate { row, col } => {
                let vp = self.transcript_viewport.get();
                if self.entries.is_empty()
                    || (self.transcript_selection.is_none() && *row >= vp.height)
                {
                    return TuiAction::None;
                }
                if let Some(pos) = vp.clamp_viewport_pos(*row, *col) {
                    let cur_width = vp.width.max(24);
                    if let Some(sel) = &mut self.transcript_selection {
                        if sel.width != cur_width {
                            sel.anchor = pos;
                            sel.focus = pos;
                            sel.width = cur_width;
                        } else {
                            sel.focus = pos;
                        }
                    } else {
                        self.transcript_selection = Some(TranscriptSelection {
                            anchor: pos,
                            focus: pos,
                            mode: TranscriptSelectionMode::Char,
                            width: cur_width,
                        });
                    }
                }
                return TuiAction::None;
            }
            TuiKey::HostSelectClear => {
                self.transcript_selection = None;
                return TuiAction::None;
            }
            TuiKey::HostSelectAll => {
                if self.entries.is_empty() {
                    self.transcript_selection = None;
                    return TuiAction::None;
                }
                let vp = self.transcript_viewport.get();
                let width = vp.width.max(24);
                let total = if vp.total > 0 {
                    vp.total
                } else {
                    crate::tui::render::build_transcript_lines(self, width).len()
                };
                if total > 0 {
                    self.transcript_selection = Some(TranscriptSelection {
                        anchor: TranscriptPos { line: 0, col: 0 },
                        focus: TranscriptPos {
                            line: total - 1,
                            col: usize::MAX / 2,
                        },
                        mode: TranscriptSelectionMode::Line,
                        width,
                    });
                }
                return TuiAction::None;
            }
            TuiKey::HostCopySelection => {
                if let Some(text) = self.selected_transcript_text() {
                    return TuiAction::CopyClipboard(text);
                }
                return TuiAction::None;
            }
            _ => {}
        }

        match &key {
            TuiKey::ScrollUp(n) => {
                self.scroll_transcript_by(*n as isize);
                return TuiAction::None;
            }
            TuiKey::ScrollDown(n) => {
                self.scroll_transcript_by(-(*n as isize));
                return TuiAction::None;
            }
            TuiKey::PageUp => {
                self.scroll_transcript_by(8);
                return TuiAction::None;
            }
            TuiKey::PageDown => {
                self.scroll_transcript_by(-8);
                return TuiAction::None;
            }
            _ => {}
        }

        if self.reverse_search.is_some() {
            return self.handle_reverse_search_key(key);
        }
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
                    self.restore_choice_draft();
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
                let len = self.composer.chars().count();
                if self.cursor_chars < len {
                    let b0 = char_to_byte(&self.composer, self.cursor_chars);
                    let b1 = char_to_byte(&self.composer, self.cursor_chars + 1);
                    self.composer.drain(b0..b1);
                    return TuiAction::None;
                }
                if self.composer.is_empty() && !self.busy {
                    return TuiAction::Exit;
                }
                return TuiAction::None;
            }
            TuiKey::CtrlR => {
                self.start_or_advance_reverse_search();
                return TuiAction::None;
            }
            TuiKey::CycleModel => {
                return self.cycle_next_model();
            }
            TuiKey::ShiftTab => {
                let rows = self.effort_picker_rows();
                if !rows.is_empty() {
                    let cur = self.effort.as_str();
                    let pos = rows.iter().position(|r| r.name == cur).unwrap_or(0);
                    let next = &rows[(pos + 1) % rows.len()];
                    return TuiAction::RunSlash(next.submit.clone());
                }
                return TuiAction::None;
            }
            TuiKey::ToggleThinking => {
                self.thinking_visible = !self.thinking_visible;
                self.transcript_selection = None;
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
            TuiKey::InspectSubagents => {
                if self.secret_prompt_for.is_some() || self.choice.is_some() {
                    return TuiAction::None;
                }
                return self.open_subagent_inspector();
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
            return handle_choice_key(self, key);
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
                } else if let Some(next_cur) = move_vertical(&self.composer, self.cursor_chars, -1)
                {
                    self.cursor_chars = next_cur;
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
                } else if let Some(next_cur) = move_vertical(&self.composer, self.cursor_chars, 1) {
                    self.cursor_chars = next_cur;
                } else if let Some(i) = self.history_idx {
                    if i + 1 < self.history.len() {
                        self.history_idx = Some(i + 1);
                        self.composer = self.history[i + 1].clone();
                    } else {
                        self.history_idx = None;
                        self.composer = std::mem::take(&mut self.draft_backup);
                    }
                    self.cursor_chars = self.composer.chars().count();
                } else if self.composer.is_empty()
                    && self.secret_prompt_for.is_none()
                    && (self.active_subagents > 0 || self.active_bg_jobs > 0)
                {
                    return self.open_subagent_inspector();
                }
            }
            TuiKey::Tab => {
                if let Some(cmd) = slash_matches.get(self.slash_index) {
                    if cmd.submit != cmd.name {
                        self.composer = cmd.submit.clone();
                        self.cursor_chars = cmd
                            .cursor_chars
                            .unwrap_or_else(|| self.composer.chars().count());
                    } else {
                        self.composer = format!("{} ", cmd.name);
                        self.cursor_chars = self.composer.chars().count();
                    }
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
                } else if self.transcript_selection.is_some() {
                    self.transcript_selection = None;
                } else if self.busy {
                    return TuiAction::Interrupt;
                }
            }
            TuiKey::Left | TuiKey::CtrlB => {
                self.cursor_chars = self.cursor_chars.saturating_sub(1);
            }
            TuiKey::Right | TuiKey::CtrlF => {
                let len = self.composer.chars().count();
                self.cursor_chars = (self.cursor_chars + 1).min(len);
            }
            TuiKey::WordLeft => {
                self.cursor_chars = word_left(&self.composer, self.cursor_chars);
            }
            TuiKey::WordRight => {
                self.cursor_chars = word_right(&self.composer, self.cursor_chars);
            }
            TuiKey::Home | TuiKey::CtrlA => {
                self.cursor_chars = line_start(&self.composer, self.cursor_chars);
            }
            TuiKey::End | TuiKey::CtrlE => {
                let target = line_end(&self.composer, self.cursor_chars);
                if target == self.cursor_chars && !self.follow.get() {
                    self.scroll_to_bottom();
                }
                self.cursor_chars = target;
            }
            TuiKey::CtrlK => {
                if kill_to_line_end(&mut self.composer, self.cursor_chars) {
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                }
            }
            TuiKey::CtrlU => {
                if kill_to_line_start(&mut self.composer, &mut self.cursor_chars) {
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                }
            }
            TuiKey::CtrlW | TuiKey::DeleteWordLeft => {
                if delete_word_left(&mut self.composer, &mut self.cursor_chars) {
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                }
            }
            TuiKey::DeleteWordRight => {
                if delete_word_right(&mut self.composer, self.cursor_chars) {
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                }
            }
            TuiKey::Newline => self.insert_str("\n"),
            TuiKey::Backspace => {
                if self.cursor_chars > 0 {
                    let byte_end = char_to_byte(&self.composer, self.cursor_chars);
                    let byte_start = char_to_byte(&self.composer, self.cursor_chars - 1);
                    self.composer.drain(byte_start..byte_end);
                    self.cursor_chars -= 1;
                    self.slash_index = 0;
                    self.picker_suppressed = false;
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                } else if self.composer.is_empty()
                    && let Some(removed) = self.pop_last_attached_image()
                {
                    self.push_system(format!("Removed image {}", removed.label), false);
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
                    if !self.composer.starts_with('/') {
                        self.transcript_selection = None;
                    }
                }
            }
            TuiKey::Char(ch) => self.insert_str(&ch.to_string()),
            TuiKey::Paste(text) => {
                let normalized = normalize_paste_text(&text);
                self.insert_str(&normalized);
            }
            TuiKey::Enter => {
                if let Some(provider) = self.secret_prompt_for.take() {
                    let secret = std::mem::take(&mut self.composer);
                    self.cursor_chars = 0;
                    self.push_user(SECRET_ECHO);
                    return TuiAction::SubmitSecret { provider, secret };
                }

                let trimmed = self.composer.trim().to_string();
                if trimmed.is_empty() && self.attached_images.is_empty() {
                    self.toggle_latest_foldable();
                    return TuiAction::None;
                }
                if !slash_matches.is_empty() {
                    let selected = slash_matches
                        .get(self.slash_index)
                        .unwrap_or(&slash_matches[0]);
                    if selected.name.starts_with('@') {
                        self.composer = selected.submit.clone();
                        self.cursor_chars = selected
                            .cursor_chars
                            .unwrap_or_else(|| self.composer.chars().count());
                        self.slash_index = 0;
                        return TuiAction::None;
                    }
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

    fn insert_str(&mut self, text: &str) {
        if self.composer.len().saturating_add(text.len()) > MAX_DRAFT_BYTES {
            self.push_system(
                "(draft hit the 256 KiB cap; further input is trimmed)",
                true,
            );
            return;
        }
        let byte_idx = char_to_byte(&self.composer, self.cursor_chars);
        self.composer.insert_str(byte_idx, text);
        self.cursor_chars += text.chars().count();
        self.slash_index = 0;
        self.picker_suppressed = false;
        if !self.composer.starts_with('/') {
            self.transcript_selection = None;
        }
    }

    pub fn scroll_transcript_by(&mut self, delta_up: isize) {
        let mut vp = self.transcript_viewport.get();
        if vp.width > 0 {
            vp.total =
                self.render_cache
                    .borrow_mut()
                    .sync(&self.entries, vp.width, self.thinking_visible);
        } else if self.entries.is_empty() {
            vp.total = 0;
        }
        let max_top = vp.max_scroll();
        let cur_top = if self.follow.get() {
            max_top
        } else {
            self.scroll_top.get().min(max_top)
        };
        let next_top = if delta_up >= 0 {
            cur_top.saturating_sub(delta_up as usize)
        } else {
            cur_top.saturating_add(delta_up.unsigned_abs()).min(max_top)
        };
        if delta_up > 0 && next_top < max_top {
            self.follow.set(false);
            self.scroll_top.set(next_top);
        } else if delta_up < 0 && next_top >= max_top {
            self.follow.set(true);
            self.scroll_top.set(max_top);
        } else if !self.follow.get() {
            self.scroll_top.set(next_top);
            if next_top >= max_top {
                self.follow.set(true);
            }
        } else {
            self.scroll_top.set(max_top);
        }
        vp.start = if self.follow.get() {
            max_top
        } else {
            self.scroll_top.get().min(max_top)
        };
        self.transcript_viewport.set(vp);
    }

    pub fn selected_transcript_text(&self) -> Option<String> {
        let sel = self.transcript_selection?;
        if sel.is_empty() {
            return None;
        }
        let width = sel.width.max(24);
        let lines = crate::tui::render::build_transcript_lines_with_meta(self, width);
        extract_selected_text_with_wraps(&lines, &sel)
    }

    pub fn last_assistant_reply_text(&self) -> Option<String> {
        self.entries.iter().rev().find_map(|entry| match entry {
            TranscriptEntry::Assistant { text } => {
                let trimmed = text.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_string())
            }
            _ => None,
        })
    }

    pub fn full_transcript_copy_text(&self) -> Option<String> {
        let mut sections = Vec::new();
        for entry in &self.entries {
            match entry {
                TranscriptEntry::User { text } if !text.trim().is_empty() => {
                    sections.push(format!("> {}", text.trim()));
                }
                TranscriptEntry::Assistant { text } if !text.trim().is_empty() => {
                    sections.push(text.trim().to_string());
                }
                _ => {}
            }
        }
        (!sections.is_empty()).then(|| sections.join("\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::InstructionLoad;

    #[test]
    fn subagent_progress_event_pushes_system_transcript_entry() {
        let mut app = TuiApp::new(TuiSessionConfig {
            provider: Some(ProviderId::Anthropic),
            model: "claude-sonnet-4-20250514".to_string(),
            cwd: PathBuf::from("/tmp"),
            effort: EffortLevel::Medium,
            context_window: 128_000,
            permission_mode: AgentPermissionMode::Ask,
            plan_mode: false,
            diagnostics: FrontMatterDiagnostics {
                skills_discovered: 0,
                skills_omitted: 0,
                scan_capped: false,
                user_instructions: InstructionLoad::NotLoaded,
                project_instructions: InstructionLoad::NotLoaded,
            },
            skills: Vec::new(),
        });

        app.apply_engine_event(&EngineEvent::SubagentProgress(
            "worker-1 running tests".to_string(),
        ));

        assert!(matches!(
            app.entries.last(),
            Some(TranscriptEntry::System { text, is_error: false })
                if text.contains("worker-1 running tests")
        ));
    }
}
