//! Interactive keyboard-navigable subagent & child CLI session inspector for `selt-agent` TUI.
//!
//! Modeled after Codex (`/subagents`), Claude Code (`/tasks` + `Ctrl+O` + `Down`), and
//! OpenCode (`Left`/`Right` sibling cycling, `Esc` back/exit):
//! - List mode: `Up`/`Down` (or `j`/`k`) selects a subagent or child CLI, `Enter` inspects it, `Esc` exits.
//! - Detail mode: `Up`/`Down`/`PgUp`/`PgDn` scrolls live trace/transcript, `Left`/`Right` switches
//!   siblings, `Esc` returns to the list (`Esc` again exits to main TUI).

use std::path::Path;

use selt_shared::subagent_inspector::{
    SubagentInspectDetail, SubagentInspectStatus, SubagentInspectSummary, SubagentTraceKind,
    list_subagent_runs, load_subagent_detail,
};

use crate::tui::state::{TuiAction, TuiApp};
use crate::tui::term::TuiKey;
use crate::tui::text::{
    sanitize_terminal_text, truncate_ansi_line, visible_width, wrap_plain_cols,
};

const RESET: &str = "\x1b[0m";
const DIM: &str = "\x1b[90m";
const BOLD: &str = "\x1b[1m";
const AMBER_BOLD: &str = "\x1b[1;33m";
const BLUE_BOLD: &str = "\x1b[1;34m";
const SELECT_HL: &str = "\x1b[7;34m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const CYAN: &str = "\x1b[36m";
const MAGENTA: &str = "\x1b[35m";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildCliSummary {
    pub terminal_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub cli: Option<String>,
    pub model: Option<String>,
    pub busy: bool,
    pub exited: bool,
    pub is_direct_child: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectableAgent {
    Subagent(SubagentInspectSummary),
    ChildSession(ChildCliSummary),
}

impl InspectableAgent {
    pub fn key(&self) -> String {
        match self {
            Self::Subagent(s) => format!("sub:{}:{}", s.parent_terminal_id, s.run_id),
            Self::ChildSession(c) => format!("cli:{}", c.terminal_id),
        }
    }

    pub fn is_active(&self) -> bool {
        match self {
            Self::Subagent(s) => s.status.is_active(),
            Self::ChildSession(c) => c.busy && !c.exited,
        }
    }

    pub fn detail_target(&self) -> InspectorDetailTarget {
        match self {
            Self::Subagent(s) => InspectorDetailTarget::Subagent {
                parent_tid: s.parent_terminal_id.clone(),
                run_id: s.run_id.clone(),
            },
            Self::ChildSession(c) => InspectorDetailTarget::ChildSession {
                terminal_id: c.terminal_id.clone(),
                session_id: c.session_id.clone(),
                title: c.title.clone(),
                cli: c.cli.clone(),
                model: c.model.clone(),
                busy: c.busy,
                exited: c.exited,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorDetailTarget {
    Subagent {
        parent_tid: String,
        run_id: String,
    },
    ChildSession {
        terminal_id: String,
        session_id: Option<String>,
        title: String,
        cli: Option<String>,
        model: Option<String>,
        busy: bool,
        exited: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorDetailData {
    Subagent(Box<SubagentInspectDetail>),
    ChildSession {
        title: String,
        cli: Option<String>,
        model: Option<String>,
        busy: bool,
        exited: bool,
        transcript: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorMode {
    List,
    Detail,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInspectorState {
    pub mode: InspectorMode,
    pub items: Vec<InspectableAgent>,
    pub selected: usize,
    pub list_loading: bool,
    pub detail_target: Option<InspectorDetailTarget>,
    pub detail: Option<InspectorDetailData>,
    pub detail_loading: bool,
    pub detail_error: Option<String>,
    pub detail_scroll: usize,
    pub detail_follow: bool,
    pub saved_composer: String,
    pub saved_cursor: usize,
}

impl SubagentInspectorState {
    pub fn open_new(saved_composer: String, saved_cursor: usize) -> Self {
        Self {
            mode: InspectorMode::List,
            items: Vec::new(),
            selected: 0,
            list_loading: true,
            detail_target: None,
            detail: None,
            detail_loading: false,
            detail_error: None,
            detail_scroll: 0,
            detail_follow: true,
            saved_composer,
            saved_cursor,
        }
    }

    pub fn apply_list(&mut self, items: Vec<InspectableAgent>) {
        let prev_key = self.items.get(self.selected).map(InspectableAgent::key);
        self.items = items;
        self.list_loading = false;
        if let Some(key) = prev_key
            && let Some(pos) = self.items.iter().position(|it| it.key() == key)
        {
            self.selected = pos;
        } else if self.items.is_empty() {
            self.selected = 0;
        } else {
            self.selected = self.selected.min(self.items.len() - 1);
        }
    }

    pub fn apply_detail(
        &mut self,
        target: &InspectorDetailTarget,
        res: Result<InspectorDetailData, String>,
    ) {
        if self.detail_target.as_ref() != Some(target) {
            return;
        }
        self.detail_loading = false;
        match res {
            Ok(data) => {
                self.detail = Some(data);
                self.detail_error = None;
            }
            Err(err) => {
                self.detail_error = Some(err);
            }
        }
    }

    pub fn selected_item(&self) -> Option<&InspectableAgent> {
        self.items.get(self.selected)
    }

    pub fn move_selection(&mut self, delta: isize) {
        let len = self.items.len();
        if len == 0 {
            self.selected = 0;
            return;
        }
        self.selected = (self.selected as isize + delta).rem_euclid(len as isize) as usize;
    }

    pub fn enter_selected(&mut self) -> Option<InspectorDetailTarget> {
        let target = self.selected_item()?.detail_target();
        self.mode = InspectorMode::Detail;
        self.detail_target = Some(target.clone());
        self.detail = None;
        self.detail_loading = true;
        self.detail_error = None;
        self.detail_scroll = 0;
        self.detail_follow = true;
        Some(target)
    }
}

/// Synchronously gather background subagents + live delegated child CLI sessions (run on bg thread).
pub fn load_inspector_list_sync(
    events_dir: Option<&Path>,
    parent_tid: Option<&str>,
) -> Vec<InspectableAgent> {
    let mut items = Vec::new();
    if let Some(dir) = events_dir {
        for sub in list_subagent_runs(dir, parent_tid) {
            items.push(InspectableAgent::Subagent(sub));
        }
    }
    let live_sessions = crate::tools::sessions::fetch_live_sessions_from_env();
    let mut child_sessions = Vec::new();
    for entry in live_sessions {
        if entry
            .get("isSelf")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(tid) = entry
            .get("terminalId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        if parent_tid == Some(tid) {
            continue;
        }
        let handoff_parent = entry
            .get("parentTerminalId")
            .or_else(|| entry.get("handoffParentTerminalId"))
            .and_then(serde_json::Value::as_str);
        let is_direct_child = parent_tid.is_some() && handoff_parent == parent_tid;
        let title = entry
            .get("title")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Session")
            .to_string();
        let cli = entry
            .get("cli")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let model = entry
            .get("model")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let session_id = entry
            .get("sessionId")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let busy = entry
            .get("busy")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let exited = entry
            .get("exited")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        child_sessions.push(ChildCliSummary {
            terminal_id: tid.to_string(),
            session_id,
            title,
            cli,
            model,
            busy,
            exited,
            is_direct_child,
        });
    }
    child_sessions.sort_by(|a, b| {
        b.is_direct_child
            .cmp(&a.is_direct_child)
            .then_with(|| (b.busy && !b.exited).cmp(&(a.busy && !a.exited)))
            .then_with(|| a.title.cmp(&b.title))
    });
    for sess in child_sessions {
        items.push(InspectableAgent::ChildSession(sess));
    }
    items
}

/// Synchronously load full detail for one selected subagent or child CLI session (run on bg thread).
pub fn load_inspector_detail_sync(
    events_dir: Option<&Path>,
    target: &InspectorDetailTarget,
) -> Result<InspectorDetailData, String> {
    match target {
        InspectorDetailTarget::Subagent { parent_tid, run_id } => {
            let dir =
                events_dir.ok_or_else(|| "subagent events directory unavailable".to_string())?;
            let detail = load_subagent_detail(dir, parent_tid, run_id)?;
            Ok(InspectorDetailData::Subagent(Box::new(detail)))
        }
        InspectorDetailTarget::ChildSession {
            terminal_id,
            session_id,
            title,
            cli,
            model,
            busy,
            exited,
        } => {
            let transcript = crate::tools::sessions::read_live_session_from_env(
                Some(terminal_id.as_str()),
                session_id.as_deref(),
            )?;
            Ok(InspectorDetailData::ChildSession {
                title: title.clone(),
                cli: cli.clone(),
                model: model.clone(),
                busy: *busy,
                exited: *exited,
                transcript,
            })
        }
    }
}

pub fn close_subagent_inspector(app: &mut TuiApp) {
    if let Some(insp) = app.subagent_inspector.take() {
        app.composer = insp.saved_composer;
        app.cursor_chars = insp.saved_cursor.min(app.composer.chars().count());
    }
}

pub fn handle_subagent_inspector_key(app: &mut TuiApp, key: TuiKey) -> TuiAction {
    let Some(insp) = app.subagent_inspector.as_mut() else {
        return TuiAction::None;
    };
    match insp.mode {
        InspectorMode::List => match key {
            TuiKey::Up | TuiKey::Char('k') => {
                insp.move_selection(-1);
                TuiAction::None
            }
            TuiKey::Down | TuiKey::Char('j') => {
                insp.move_selection(1);
                TuiAction::None
            }
            TuiKey::Home | TuiKey::Char('g') => {
                insp.selected = 0;
                TuiAction::None
            }
            TuiKey::End | TuiKey::Char('G') => {
                insp.selected = insp.items.len().saturating_sub(1);
                TuiAction::None
            }
            TuiKey::Enter => {
                if let Some(target) = insp.enter_selected() {
                    TuiAction::LoadSubagentDetail(target)
                } else {
                    TuiAction::None
                }
            }
            TuiKey::Char('r') => {
                insp.list_loading = true;
                TuiAction::RefreshSubagentList
            }
            TuiKey::Esc | TuiKey::CtrlC | TuiKey::Char('q') | TuiKey::InspectSubagents => {
                close_subagent_inspector(app);
                TuiAction::None
            }
            _ => TuiAction::None,
        },
        InspectorMode::Detail => match key {
            TuiKey::Esc => {
                insp.mode = InspectorMode::List;
                insp.detail_target = None;
                insp.detail_loading = false;
                TuiAction::RefreshSubagentList
            }
            TuiKey::Char('q') | TuiKey::CtrlC | TuiKey::InspectSubagents => {
                close_subagent_inspector(app);
                TuiAction::None
            }
            TuiKey::Up | TuiKey::Char('k') => {
                insp.detail_follow = false;
                insp.detail_scroll = insp.detail_scroll.saturating_sub(1);
                TuiAction::None
            }
            TuiKey::Down | TuiKey::Char('j') => {
                insp.detail_scroll = insp.detail_scroll.saturating_add(1);
                TuiAction::None
            }
            TuiKey::ScrollUp(n) => {
                insp.detail_follow = false;
                insp.detail_scroll = insp.detail_scroll.saturating_sub(n);
                TuiAction::None
            }
            TuiKey::ScrollDown(n) => {
                insp.detail_scroll = insp.detail_scroll.saturating_add(n);
                TuiAction::None
            }
            TuiKey::PageUp => {
                insp.detail_follow = false;
                insp.detail_scroll = insp.detail_scroll.saturating_sub(10);
                TuiAction::None
            }
            TuiKey::PageDown => {
                insp.detail_scroll = insp.detail_scroll.saturating_add(10);
                TuiAction::None
            }
            TuiKey::Home | TuiKey::Char('g') => {
                insp.detail_follow = false;
                insp.detail_scroll = 0;
                TuiAction::None
            }
            TuiKey::End | TuiKey::Char('G') => {
                insp.detail_follow = true;
                TuiAction::None
            }
            TuiKey::Left | TuiKey::Char('[') => {
                if insp.items.len() > 1 {
                    insp.move_selection(-1);
                    if let Some(target) = insp.enter_selected() {
                        return TuiAction::LoadSubagentDetail(target);
                    }
                }
                TuiAction::None
            }
            TuiKey::Right | TuiKey::Char(']') => {
                if insp.items.len() > 1 {
                    insp.move_selection(1);
                    if let Some(target) = insp.enter_selected() {
                        return TuiAction::LoadSubagentDetail(target);
                    }
                }
                TuiAction::None
            }
            TuiKey::Char('r') => {
                if let Some(target) = insp.detail_target.clone() {
                    insp.detail_loading = true;
                    TuiAction::LoadSubagentDetail(target)
                } else {
                    TuiAction::None
                }
            }
            _ => TuiAction::None,
        },
    }
}

fn status_glyph(status: SubagentInspectStatus) -> (&'static str, &'static str) {
    match status {
        SubagentInspectStatus::Running | SubagentInspectStatus::Settling => (CYAN, "●"),
        SubagentInspectStatus::Settled => (GREEN, "✓"),
        SubagentInspectStatus::Failed => (RED, "✗"),
        SubagentInspectStatus::Killed => (DIM, "⊘"),
    }
}

fn build_detail_body_lines(insp: &SubagentInspectorState, w: usize) -> Vec<String> {
    let wrap_w = w.saturating_sub(4).max(16);
    let mut lines = Vec::new();
    if let Some(ref err) = insp.detail_error {
        lines.push(format!(
            " {RED}Error: {}{RESET}",
            sanitize_terminal_text(err)
        ));
        return lines;
    }
    let Some(ref data) = insp.detail else {
        if insp.detail_loading {
            lines.push(format!(" {DIM}Loading live output…{RESET}"));
        } else {
            lines.push(format!(" {DIM}No output captured yet.{RESET}"));
        }
        return lines;
    };

    match data {
        InspectorDetailData::Subagent(d) => {
            let (scol, sglyph) = status_glyph(d.summary.status);
            let mut meta = vec![
                format!("{scol}{sglyph} {}{RESET}", d.summary.status.as_str()),
                format!(
                    "{DIM}{}/{}{RESET}",
                    sanitize_terminal_text(&d.summary.provider),
                    sanitize_terminal_text(&d.summary.model)
                ),
            ];
            if !d.summary.effort.is_empty() {
                meta.push(format!(
                    "{DIM}effort {}{RESET}",
                    sanitize_terminal_text(&d.summary.effort)
                ));
            }
            if d.summary.read_only {
                meta.push(format!("{CYAN}read-only{RESET}"));
            }
            lines.push(format!(" {}", meta.join("  ·  ")));

            if !d.summary.paths.is_empty() {
                lines.push(format!(
                    " {DIM}Claimed:{RESET} {}",
                    sanitize_terminal_text(&d.summary.paths.join(", "))
                ));
            }
            if !d.touched.is_empty() {
                lines.push(format!(
                    " {GREEN}Touched:{RESET} {}",
                    sanitize_terminal_text(&d.touched.join(", "))
                ));
            }
            lines.push(String::new());

            lines.push(format!(" {BLUE_BOLD}TASK{RESET}"));
            for l in wrap_plain_cols(&sanitize_terminal_text(&d.brief), wrap_w) {
                lines.push(format!("   {l}"));
            }

            if !d.events.is_empty() {
                lines.push(String::new());
                lines.push(format!(" {BLUE_BOLD}ACTIVITY ({}){RESET}", d.events.len()));
                for ev in &d.events {
                    let (tag_color, marker) = match ev.kind {
                        SubagentTraceKind::ToolStart => (YELLOW, "…"),
                        SubagentTraceKind::ToolEnd => match ev.ok {
                            Some(false) => (RED, "✗"),
                            _ => (GREEN, "✓"),
                        },
                        SubagentTraceKind::ToolOutput => (DIM, "↳"),
                        SubagentTraceKind::Assistant => (CYAN, "◆"),
                        SubagentTraceKind::Outbox => (CYAN, "·"),
                        SubagentTraceKind::Inbox => (MAGENTA, "→"),
                        SubagentTraceKind::Intervention => (YELLOW, "!"),
                        SubagentTraceKind::Start => (DIM, "▸"),
                        SubagentTraceKind::Settled => match ev.ok {
                            Some(false) => (RED, "✗"),
                            _ => (GREEN, "✓"),
                        },
                    };
                    let safe_label = sanitize_terminal_text(&ev.label);
                    if ev.detail.is_empty() {
                        lines.push(format!("   {tag_color}{marker} {safe_label}{RESET}"));
                    } else if matches!(
                        ev.kind,
                        SubagentTraceKind::Assistant | SubagentTraceKind::ToolOutput
                    ) {
                        lines.push(format!("   {tag_color}{marker} {safe_label}{RESET}"));
                        for l in wrap_plain_cols(
                            &sanitize_terminal_text(&ev.detail),
                            wrap_w.saturating_sub(2),
                        ) {
                            lines.push(format!("     {DIM}{l}{RESET}"));
                        }
                    } else {
                        let summary = sanitize_terminal_text(&ev.detail);
                        lines.push(format!(
                            "   {tag_color}{marker} {safe_label}{RESET} {DIM}{summary}{RESET}"
                        ));
                    }
                }
            }

            if let Some(ref res) = d.result {
                lines.push(String::new());
                lines.push(format!(" {GREEN}{BOLD}RESULT{RESET}"));
                for raw_line in res.lines() {
                    let clean = sanitize_terminal_text(raw_line);
                    if clean.is_empty() {
                        lines.push(String::new());
                    } else {
                        for l in wrap_plain_cols(&clean, wrap_w) {
                            lines.push(format!("   {l}"));
                        }
                    }
                }
            }
            if let Some(ref err) = d.error {
                lines.push(String::new());
                lines.push(format!(" {RED}{BOLD}ERROR{RESET}"));
                for l in wrap_plain_cols(&sanitize_terminal_text(err), wrap_w) {
                    lines.push(format!("   {RED}{l}{RESET}"));
                }
            }
        }
        InspectorDetailData::ChildSession {
            title: _,
            cli,
            model,
            busy,
            exited,
            transcript,
        } => {
            let (scol, sstate) = if *exited {
                (DIM, "exited")
            } else if *busy {
                (CYAN, "working")
            } else {
                (GREEN, "idle")
            };
            let mut meta = vec![format!("{scol}● {sstate}{RESET}")];
            if let Some(c) = cli {
                meta.push(format!("{MAGENTA}{}{RESET}", sanitize_terminal_text(c)));
            }
            if let Some(m) = model {
                meta.push(format!("{DIM}{}{RESET}", sanitize_terminal_text(m)));
            }
            lines.push(format!(" {}", meta.join("  ·  ")));
            lines.push(String::new());
            for raw_line in transcript.lines() {
                let clean = sanitize_terminal_text(raw_line);
                if clean.is_empty() {
                    lines.push(String::new());
                } else {
                    for l in wrap_plain_cols(&clean, wrap_w) {
                        lines.push(format!(" {l}"));
                    }
                }
            }
        }
    }
    lines
}

/// Render the full-screen inspector overlay rows (exact height `rows`) and hardware cursor (`None`).
pub fn render_subagent_inspector_screen(
    app: &TuiApp,
    cols: usize,
    rows: usize,
) -> (Vec<String>, Option<(usize, usize)>) {
    let w = cols.max(24);
    let h = rows.max(8);
    let Some(insp) = &app.subagent_inspector else {
        return (vec![String::new(); h], None);
    };

    let active_count = insp.items.iter().filter(|i| i.is_active()).count();
    let total_count = insp.items.len();

    let header = match insp.mode {
        InspectorMode::List => {
            let count_meta = if insp.list_loading && total_count == 0 {
                "loading…".to_string()
            } else {
                format!("{active_count} active · {total_count} total")
            };
            format!(
                " {AMBER_BOLD}▸{RESET} {BOLD}Subagents & Child Sessions{RESET}  {DIM}·  {count_meta}{RESET}"
            )
        }
        InspectorMode::Detail => {
            let title = match &insp.detail_target {
                Some(InspectorDetailTarget::Subagent { run_id, .. }) => {
                    format!("Subagent {run_id}")
                }
                Some(InspectorDetailTarget::ChildSession { title, cli, .. }) => match cli {
                    Some(c) => format!("{title} ({c})"),
                    None => title.clone(),
                },
                None => "Inspector".to_string(),
            };
            let pos = if total_count > 1 {
                format!("  {DIM}({}/{}){RESET}", insp.selected + 1, total_count)
            } else {
                String::new()
            };
            format!(
                " {AMBER_BOLD}▸{RESET} {BOLD}{}{RESET}{pos}",
                sanitize_terminal_text(&title)
            )
        }
    };

    let rule = format!("{DIM}{}{RESET}", "─".repeat(w));
    let footer = match insp.mode {
        InspectorMode::List => {
            format!(" {DIM}↑/↓ select  ·  Enter inspect  ·  r refresh  ·  Esc close{RESET}")
        }
        InspectorMode::Detail => {
            let switch = if total_count > 1 {
                "←/→ switch  ·  "
            } else {
                ""
            };
            format!(" {DIM}↑/↓ scroll  ·  {switch}r refresh  ·  Esc back  ·  q close{RESET}")
        }
    };

    // Layout: header (1) + top rule (1) + body (h - 4) + bottom rule (1) + footer (1)
    let body_h = h.saturating_sub(4).max(1);
    let mut body_lines: Vec<String> = Vec::new();

    match insp.mode {
        InspectorMode::List => {
            if insp.items.is_empty() {
                body_lines.push(String::new());
                if insp.list_loading {
                    body_lines.push(format!(
                        " {DIM}Scanning subagents and child sessions…{RESET}"
                    ));
                } else {
                    body_lines.push(format!(
                        " {DIM}No background subagents or child CLI sessions found.{RESET}"
                    ));
                    body_lines.push(format!(
                        " {DIM}Spawn subagents with spawn_subagent or hand off to another CLI to inspect them here.{RESET}"
                    ));
                }
            } else {
                let mut rows_built: Vec<(Option<usize>, String)> = Vec::new();
                let mut added_sub_hdr = false;
                let mut added_cli_hdr = false;
                for (idx, item) in insp.items.iter().enumerate() {
                    let is_sel = idx == insp.selected;
                    match item {
                        InspectableAgent::Subagent(s) => {
                            if !added_sub_hdr {
                                added_sub_hdr = true;
                                rows_built.push((None, format!(" {BLUE_BOLD}SUBAGENTS{RESET}")));
                            }
                            let (scol, glyph) = status_glyph(s.status);
                            let marker = if is_sel { "▸" } else { " " };
                            let kind_tag = if s.read_only { "ro" } else { "sub" };
                            let activity = s.latest_activity.as_deref().unwrap_or(s.task.as_str());
                            let safe_id = sanitize_terminal_text(&s.run_id);
                            let safe_model = sanitize_terminal_text(&s.model);
                            let safe_act = sanitize_terminal_text(activity);
                            let line = if is_sel {
                                format!(
                                    "{SELECT_HL} {marker} {glyph} {safe_id:<6} [{kind_tag}]  {safe_act}  ({safe_model})"
                                )
                            } else {
                                format!(
                                    " {marker} {scol}{glyph}{RESET} {BOLD}{safe_id:<6}{RESET} {DIM}[{kind_tag}]{RESET}  {safe_act}  {DIM}{safe_model}{RESET}"
                                )
                            };
                            rows_built.push((Some(idx), line));
                        }
                        InspectableAgent::ChildSession(c) => {
                            if !added_cli_hdr {
                                if added_sub_hdr {
                                    rows_built.push((None, String::new()));
                                }
                                added_cli_hdr = true;
                                rows_built.push((
                                    None,
                                    format!(" {BLUE_BOLD}CHILD & PEER CLI SESSIONS{RESET}"),
                                ));
                            }
                            let (scol, glyph) = if c.exited {
                                (DIM, "⊘")
                            } else if c.busy {
                                (CYAN, "●")
                            } else {
                                (GREEN, "✓")
                            };
                            let marker = if is_sel { "▸" } else { " " };
                            let cli_tag = c.cli.as_deref().unwrap_or("agent");
                            let rel = if c.is_direct_child { "child" } else { "peer" };
                            let safe_title = sanitize_terminal_text(&c.title);
                            let model_part = c
                                .model
                                .as_deref()
                                .map(|m| format!("  {}", sanitize_terminal_text(m)))
                                .unwrap_or_default();
                            let line = if is_sel {
                                format!(
                                    "{SELECT_HL} {marker} {glyph} {safe_title}  [{cli_tag} · {rel}]{model_part}"
                                )
                            } else {
                                format!(
                                    " {marker} {scol}{glyph}{RESET} {BOLD}{safe_title}{RESET}  {MAGENTA}[{cli_tag}]{RESET} {DIM}{rel}{model_part}{RESET}"
                                )
                            };
                            rows_built.push((Some(idx), line));
                        }
                    }
                }
                let sel_row = rows_built
                    .iter()
                    .position(|(i, _)| *i == Some(insp.selected))
                    .unwrap_or(0);
                let total_rows = rows_built.len();
                let start = if total_rows <= body_h {
                    0
                } else {
                    sel_row
                        .saturating_sub(body_h / 2)
                        .min(total_rows.saturating_sub(body_h))
                };
                let end = (start + body_h).min(total_rows);
                for (_, line) in &rows_built[start..end] {
                    let padded = if visible_width(line) < w && line.starts_with(SELECT_HL) {
                        format!(
                            "{line}{}",
                            " ".repeat(w.saturating_sub(visible_width(line)))
                        )
                    } else {
                        line.clone()
                    };
                    body_lines.push(padded);
                }
            }
        }
        InspectorMode::Detail => {
            let all = build_detail_body_lines(insp, w);
            let max_scroll = all.len().saturating_sub(body_h);
            let start = if insp.detail_follow {
                max_scroll
            } else {
                insp.detail_scroll.min(max_scroll)
            };
            let end = (start + body_h).min(all.len());
            body_lines.extend(all[start..end].iter().cloned());
        }
    }

    let mut out = Vec::with_capacity(h);
    out.push(truncate_ansi_line(&header, w));
    out.push(truncate_ansi_line(&rule, w));
    for line in body_lines.into_iter().take(body_h) {
        out.push(truncate_ansi_line(&line, w));
    }
    while out.len() + 2 < h {
        out.push(String::new());
    }
    out.push(truncate_ansi_line(&rule, w));
    out.push(truncate_ansi_line(&footer, w));
    (out, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::front_matter::{FrontMatterDiagnostics, InstructionLoad};
    use crate::models::EffortLevel;
    use crate::tui::state::TuiSessionConfig;
    use selt_shared::permissions::AgentPermissionMode;
    use std::path::PathBuf;

    fn test_app() -> TuiApp {
        TuiApp::new(TuiSessionConfig {
            provider: None,
            model: "test-model".to_string(),
            cwd: PathBuf::from("."),
            effort: EffortLevel::Medium,
            context_window: 100_000,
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
        })
    }

    fn sample_items() -> Vec<InspectableAgent> {
        vec![
            InspectableAgent::Subagent(SubagentInspectSummary {
                parent_terminal_id: "term-1".to_string(),
                run_id: "bg-1".to_string(),
                task: "Audit auth module".to_string(),
                provider: "anthropic".to_string(),
                model: "claude-sonnet-4-5".to_string(),
                effort: "medium".to_string(),
                read_only: true,
                paths: vec![],
                status: SubagentInspectStatus::Running,
                created_at: 1000,
                settled_at: None,
                latest_activity: Some("read_file src/auth.rs".to_string()),
                touched_count: 0,
                error: None,
            }),
            InspectableAgent::ChildSession(ChildCliSummary {
                terminal_id: "term-2".to_string(),
                session_id: Some("sess-2".to_string()),
                title: "Codex worker".to_string(),
                cli: Some("codex".to_string()),
                model: Some("gpt-5".to_string()),
                busy: true,
                exited: false,
                is_direct_child: true,
            }),
        ]
    }

    #[test]
    fn keyboard_navigation_up_down_enter_detail_esc_back_and_exit() {
        let mut app = test_app();
        app.composer = "keep my draft".to_string();
        app.cursor_chars = 5;

        // Open via Ctrl+O preserves draft
        let act = app.handle_key(TuiKey::InspectSubagents);
        assert_eq!(act, TuiAction::RefreshSubagentList);
        assert!(app.subagent_inspector.is_some());

        app.subagent_inspector
            .as_mut()
            .unwrap()
            .apply_list(sample_items());
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 0);

        // Down selects second item (child CLI)
        assert_eq!(app.handle_key(TuiKey::Down), TuiAction::None);
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 1);

        // Up returns to first item
        assert_eq!(app.handle_key(TuiKey::Up), TuiAction::None);
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 0);

        // Enter opens detail and requests load
        let enter_act = app.handle_key(TuiKey::Enter);
        assert!(matches!(
            enter_act,
            TuiAction::LoadSubagentDetail(InspectorDetailTarget::Subagent { ref run_id, .. }) if run_id == "bg-1"
        ));
        assert_eq!(
            app.subagent_inspector.as_ref().unwrap().mode,
            InspectorMode::Detail
        );

        // Right cycles directly to sibling child CLI
        let right_act = app.handle_key(TuiKey::Right);
        assert!(matches!(
            right_act,
            TuiAction::LoadSubagentDetail(InspectorDetailTarget::ChildSession { ref terminal_id, .. }) if terminal_id == "term-2"
        ));
        assert_eq!(app.subagent_inspector.as_ref().unwrap().selected, 1);

        // First Esc returns from Detail to List
        let back_act = app.handle_key(TuiKey::Esc);
        assert_eq!(back_act, TuiAction::RefreshSubagentList);
        assert_eq!(
            app.subagent_inspector.as_ref().unwrap().mode,
            InspectorMode::List
        );

        // Second Esc closes inspector and restores composer draft
        assert_eq!(app.handle_key(TuiKey::Esc), TuiAction::None);
        assert!(app.subagent_inspector.is_none());
        assert_eq!(app.composer, "keep my draft");
        assert_eq!(app.cursor_chars, 5);
    }

    #[test]
    fn down_arrow_on_empty_composer_opens_inspector_when_subagents_active() {
        let mut app = test_app();
        app.active_subagents = 2;
        let act = app.handle_key(TuiKey::Down);
        assert_eq!(act, TuiAction::RefreshSubagentList);
        assert!(app.subagent_inspector.is_some());
    }

    #[test]
    fn renders_list_and_detail_without_panicking() {
        let mut app = test_app();
        app.subagent_inspector = Some(SubagentInspectorState::open_new(String::new(), 0));
        app.subagent_inspector
            .as_mut()
            .unwrap()
            .apply_list(sample_items());
        let (rows, cursor) = render_subagent_inspector_screen(&app, 90, 20);
        assert_eq!(rows.len(), 20);
        assert!(cursor.is_none());
        let joined = rows.join("\n");
        assert!(joined.contains("Subagents & Child Sessions"));
        assert!(joined.contains("bg-1"));
        assert!(joined.contains("Codex worker"));
    }
}
