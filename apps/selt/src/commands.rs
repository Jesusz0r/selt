//! Application command execution, project cycling, and multi-file save helpers.

use std::path::PathBuf;

use rune::{Key, KeyEvent, TextEdit, Tx};
use selt_editor::model::EditorContent;
use selt_runtime::github::{resolve_repo_for_root, spawn_github_intake};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::github_ref::parse_github_ref_or_url;
use selt_shared::project_keys::sanitize_session_dir;
use selt_shared::web_preview::PreviewEditAction;
use selt_terminal::state::TerminalLayout;

use crate::app::{ActivePane, AppState};
use crate::explorer::NewEntryKind;
use crate::palette::{PaletteItem, PaletteMode};

impl AppState {
    pub(crate) fn save_all_files(&mut self) {
        let Some(project) = self.workspace.active_project() else {
            return;
        };
        let root = project.root.clone();
        let storage_key = project.storage_key.clone();
        let dirty_tabs: Vec<(String, String, String)> = self
            .editor
            .tabs
            .iter()
            .filter(|t| t.dirty)
            .filter_map(|t| match &t.content {
                EditorContent::Code { edit, language, .. } => {
                    Some((t.rel_path.clone(), edit.text.clone(), language.clone()))
                }
                _ => None,
            })
            .collect();
        if dirty_tabs.is_empty() {
            return;
        }
        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let mut saved = 0usize;
        for (rel_path, content, language) in dirty_tabs {
            match WorkspaceManager::write_text_file(&root, &rel_path, &content) {
                Ok(()) => {
                    self.editor.mark_saved(&rel_path, &content);
                    let _ = self.drafts.clear_draft(&storage_key, &rel_path);
                    self.lsp.did_save(&root, &rel_path, &language);
                    saved += 1;
                }
                Err(err) => {
                    self.status_message = Some(format!("Save failed ({rel_path}): {err}"));
                    self.leases.release(&lease);
                    return;
                }
            }
        }
        self.leases.release(&lease);
        self.status_message = Some(format!("Saved {saved} file(s)"));
    }

    pub(crate) fn toggle_terminal_fullscreen(&mut self) {
        self.terminal_fullscreen = !self.terminal_fullscreen;
        if self.terminal_fullscreen {
            self.show_terminal = true;
            self.attention_open = false;
            self.settings_open = false;
        }
    }

    pub(crate) fn select_project_index(&mut self, idx: usize) {
        if self.workspace.set_active(idx) {
            self.expanded_dirs.clear();
            self.explorer_kbd.reset();
            self.explorer_content.clear();
            self.refresh_active_branch();
            self.refresh_tree();
            crate::terminal_chooser::sync_terminals_for_active_project(self);
            let _ = self.workspace.save_preferences(&self.prefs);
        }
    }

    pub(crate) fn cycle_project(&mut self, delta: isize) {
        let len = self.workspace.projects().len();
        if len <= 1 {
            return;
        }
        let cur = self.workspace.active_index().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.select_project_index(next);
    }

    pub(crate) fn minimize_terminal(&mut self) {
        if self.terminal_fullscreen {
            self.terminal_fullscreen = false;
            return;
        }
        self.show_terminal = false;
        if !self.show_editor && !self.show_preview {
            self.show_editor = true;
        }
    }

    pub(crate) fn minimize_editor(&mut self) {
        self.show_preview = false;
        self.show_editor = false;
        if !self.show_terminal {
            self.show_terminal = true;
        }
    }

    pub(crate) fn set_terminal_layout(&mut self, layout: TerminalLayout) {
        self.terminal_fullscreen = false;
        self.terminals.layout = layout;
        self.split_ratio = 0.50;
    }

    pub(crate) fn run_command(&mut self, cmd: &str, tx: &mut Tx) {
        self.palette.close();
        if let Some(num) = cmd.strip_prefix("project-")
            && let Ok(n) = num.parse::<usize>()
            && (1..=9).contains(&n)
        {
            self.select_project_index(n - 1);
            return;
        }
        match cmd {
            "open-settings" => {
                self.attention_open = false;
                self.settings_open = !self.settings_open;
            }
            "attention" => {
                self.settings_open = false;
                self.attention_open = !self.attention_open;
            }
            "fullscreen" => self.toggle_terminal_fullscreen(),
            "toggle-explorer" => {
                self.terminal_fullscreen = false;
                self.show_explorer = !self.show_explorer;
            }
            "toggle-terminal" => {
                self.terminal_fullscreen = false;
                self.show_terminal = !self.show_terminal;
                if !self.show_terminal && !self.show_editor && !self.show_preview {
                    self.show_editor = true;
                }
            }
            "toggle-editor" => {
                self.terminal_fullscreen = false;
                if self.show_preview {
                    self.show_preview = false;
                    self.show_editor = true;
                } else {
                    self.show_editor = !self.show_editor;
                    if !self.show_editor && !self.show_terminal {
                        self.show_terminal = true;
                    }
                }
            }
            "save" => self.save_active_file(),
            "save-all" => self.save_all_files(),
            "new-file" => self.start_new_entry_in(NewEntryKind::File, None, tx),
            "new-folder" => self.start_new_entry_in(NewEntryKind::Folder, None, tx),
            "next-project" => self.cycle_project(1),
            "previous-project" => self.cycle_project(-1),
            "quick-open" => self.open_palette(PaletteMode::QuickOpen, tx),
            "content-search" => self.open_palette(PaletteMode::ContentSearch, tx),
            "command-palette" => self.open_palette(PaletteMode::All, tx),
            "import-github" => {
                self.open_palette(PaletteMode::All, tx);
                self.status_message =
                    Some("Paste a GitHub issue/PR URL or owner/repo#123".to_string());
            }
            "open-folder" => {
                tx.open_folder(
                    rune::FileDialogOptions {
                        title: "Open project folder".into(),
                        ..Default::default()
                    },
                    |state: &mut AppState, result, _tx| {
                        if let Ok(Some(path)) = result
                            && state.open_project_dir(&path).is_ok()
                        {
                            crate::terminal_chooser::sync_terminals_for_active_project(state);
                        }
                    },
                );
            }
            "refresh" => self.refresh_tree(),
            "new-terminal" => {
                self.context_menu = None;
                self.attention_open = false;
                self.settings_open = false;
                self.palette.close();
                self.terminal_chooser.open();
                tx.focus("terminal-chooser", false);
            }
            "terminal.new_agent" => {
                self.terminal_chooser.close();
                self.spawn_core_agent();
            }
            "close-terminal" => {
                if let Some(idx) = self.terminals.active {
                    self.terminals.close_tab(idx);
                    crate::terminal_chooser::save_active_roster(self);
                }
            }
            "next-terminal" => self.terminals.next_tab(),
            "previous-terminal" => self.terminals.prev_tab(),
            "abort-terminal" => self.terminals.send_interrupt(),
            "terminal-find" => {
                self.show_terminal = true;
                self.terminals.find_open = !self.terminals.find_open;
            }
            "layout-terminal-left" => self.set_terminal_layout(TerminalLayout::Left),
            "layout-terminal-right" => self.set_terminal_layout(TerminalLayout::Right),
            "layout-terminal-top" => self.set_terminal_layout(TerminalLayout::Top),
            "layout-terminal-bottom" => self.set_terminal_layout(TerminalLayout::Bottom),
            "open-web-preview" => {
                self.terminal_fullscreen = false;
                self.show_preview = true;
                self.active_pane = ActivePane::Preview;
                if self.previews.active_session().is_none()
                    && self.preview_url_input.text.trim().is_empty()
                {
                    self.preview_url_input.text = "http://localhost:3000".into();
                }
            }
            "copy" | "cut" | "paste" | "select-all" | "undo" | "redo" | "find" => {
                self.dispatch_edit_command(cmd, tx);
            }
            "zoom-in" | "zoom-out" | "zoom-reset" => {
                let term_focused = self.active_pane == ActivePane::Terminal
                    && self
                        .editor
                        .active_text_edit_mut()
                        .is_none_or(|e| !e.focused);
                self.update_prefs(|p| {
                    let target = if term_focused {
                        &mut p.terminal_font_size
                    } else {
                        &mut p.editor_font_size
                    };
                    *target = match cmd {
                        "zoom-in" => (*target + 1).min(20),
                        "zoom-out" => target.saturating_sub(1).max(10),
                        _ => 13,
                    };
                });
            }
            _ => {
                self.status_message = Some(format!("Command: {cmd}"));
            }
        }
    }

    pub(crate) fn active_preview_id(&self) -> Option<String> {
        self.previews
            .active_session()
            .map(|p| p.state.preview_id.clone())
    }

    pub(crate) fn open_palette(&mut self, mode: PaletteMode, tx: &mut Tx) {
        self.attention_open = false;
        self.settings_open = false;
        let root = self.active_root();
        let projects = self
            .workspace
            .projects()
            .iter()
            .map(|p| (p.name.clone(), p.root.to_string_lossy().to_string()))
            .collect();
        self.palette.open_with(mode, root.as_deref(), projects);
        tx.focus("palette-query", false);
    }

    pub(crate) fn open_github_ref(&mut self, raw_ref: &str) {
        let default_repo = self
            .active_root()
            .as_deref()
            .and_then(resolve_repo_for_root);
        match parse_github_ref_or_url(raw_ref, default_repo.as_ref()) {
            Ok(parsed) => {
                let label = parsed.short_label();
                self.last_github_ref = Some(label.clone());
                self.status_message = Some(format!("Fetching GitHub {label}…"));
                self.github_intake_rx = Some(spawn_github_intake(parsed, self.bg_wake.clone()));
            }
            Err(err) => {
                self.status_message = Some(err);
            }
        }
    }

    pub(crate) fn activate_palette_item(&mut self, item: PaletteItem, tx: &mut Tx) {
        match item {
            PaletteItem::Github(gh) => {
                self.palette.close();
                self.open_github_ref(&gh.raw_ref);
            }
            PaletteItem::File(m) => {
                self.active_pane = ActivePane::Editor;
                self.palette.close();
                self.open_file(&m.rel_path, false);
            }
            PaletteItem::Command(def) => {
                self.run_command(def.command, tx);
            }
            PaletteItem::Project { index, .. } => {
                self.palette.close();
                self.select_project_index(index);
            }
            PaletteItem::Content(hit) => {
                self.open_content_search_hit(hit.rel_path, hit.line, hit.col);
            }
        }
    }

    pub(crate) fn open_content_search_hit(&mut self, rel: String, line: usize, col: usize) {
        self.active_pane = ActivePane::Editor;
        let query = self.palette.query.text.trim().to_string();
        if !query.is_empty() {
            let hits = self.palette.content_matches.clone();
            let truncated = self.palette.content_truncated;
            self.explorer_content
                .show(query, true, hits, truncated, None);
            if truncated && let Some(root) = self.active_root() {
                self.explorer_content.rerun(&root);
            }
            self.show_explorer = true;
        }
        self.palette.close();
        self.open_file(&rel, false);
        self.editor.goto_line_col(line, col);
    }

    pub(crate) fn close_editor_tab(&mut self, idx: usize) {
        if let Some((rel_path, language)) = self.editor.close_tab(idx)
            && let Some(root) = self.active_root()
        {
            self.lsp.did_close(&root, &rel_path, &language);
        }
    }

    pub(crate) fn close_other_editor_tabs(&mut self, keep_idx: usize) {
        let closed = self.editor.close_other_tabs(keep_idx);
        if let Some(root) = self.active_root() {
            for (rel_path, language) in closed {
                self.lsp.did_close(&root, &rel_path, &language);
            }
        }
    }

    pub(crate) fn send_preview_edit_action(&mut self, action: PreviewEditAction) {
        if let Some(id) = self.active_preview_id()
            && let Err(err) = self.previews.edit_action(&id, action)
        {
            self.status_message = Some(err);
        }
    }

    fn focused_text_edit_mut(&mut self) -> Option<(&mut TextEdit, bool)> {
        if self.palette.query.focused {
            return Some((&mut self.palette.query, false));
        }
        if self.explorer_filter.focused {
            return Some((&mut self.explorer_filter, false));
        }
        if self.new_entry_input.focused {
            return Some((&mut self.new_entry_input, false));
        }
        if self.rename_input.focused {
            return Some((&mut self.rename_input, false));
        }
        if self.preview_url_input.focused {
            return Some((&mut self.preview_url_input, false));
        }
        if self.preview_note_input.focused {
            return Some((&mut self.preview_note_input, false));
        }
        if self.preview_errors_note_input.focused {
            return Some((&mut self.preview_errors_note_input, false));
        }
        if self.terminals.find_query.focused {
            return Some((&mut self.terminals.find_query, false));
        }
        if self.editor.find_input.focused {
            return Some((&mut self.editor.find_input, false));
        }
        if let Some(edit) = self.editor.active_text_edit_mut()
            && edit.focused
        {
            return Some((edit, true));
        }
        None
    }

    fn apply_text_edit_action(edit: &mut TextEdit, cmd: &str, tx: &mut Tx) -> bool {
        match cmd {
            "copy" => {
                let sel = edit.selected().to_string();
                if !sel.is_empty() {
                    tx.copy(sel);
                }
                false
            }
            "cut" => {
                let sel = edit.selected().to_string();
                if sel.is_empty() {
                    return false;
                }
                tx.copy(sel);
                edit.insert("");
                true
            }
            "select-all" => {
                let len = edit.text.len();
                edit.set_selection(0, len);
                false
            }
            "undo" => {
                edit.undo();
                true
            }
            "redo" => {
                edit.redo();
                true
            }
            _ => false,
        }
    }

    pub(crate) fn apply_code_editor_action(&mut self, cmd: &str, tx: &mut Tx) {
        if cmd == "paste" {
            tx.read_clipboard(|s: &mut AppState, content, _| {
                let txt = content.text();
                if !txt.is_empty()
                    && let Some(edit) = s.editor.active_text_edit_mut()
                {
                    edit.insert(txt);
                    s.on_after_editor_edit();
                }
            });
            return;
        }
        let Some(edit) = self.editor.active_text_edit_mut() else {
            return;
        };
        if Self::apply_text_edit_action(edit, cmd, tx) {
            self.on_after_editor_edit();
        }
    }

    pub(crate) fn dispatch_edit_command(&mut self, cmd: &str, tx: &mut Tx) {
        if cmd == "find" {
            let editor_focused = self
                .editor
                .active_text_edit_mut()
                .is_some_and(|e| e.focused)
                || self.editor.find_input.focused;
            if (editor_focused || self.active_pane == ActivePane::Editor)
                && self.show_editor
                && !self.terminal_fullscreen
            {
                self.editor.open_find();
                tx.focus("editor-find-input", false);
            } else if self.show_terminal || self.terminal_fullscreen {
                self.show_terminal = true;
                self.terminals.find_open = true;
            } else if self.show_editor {
                self.editor.open_find();
                tx.focus("editor-find-input", false);
            }
            return;
        }

        if let Some((edit, is_code)) = self.focused_text_edit_mut() {
            if cmd == "paste" {
                tx.read_clipboard(move |s: &mut AppState, content, _| {
                    let txt = content.text();
                    if !txt.is_empty()
                        && let Some((ed, code)) = s.focused_text_edit_mut()
                    {
                        ed.insert(txt);
                        if code {
                            s.on_after_editor_edit();
                        } else if s.editor.find_input.focused {
                            s.editor.refresh_find_matches();
                        }
                    }
                });
                return;
            }
            let mutated = Self::apply_text_edit_action(edit, cmd, tx);
            if mutated && is_code {
                self.on_after_editor_edit();
            } else if mutated && self.editor.find_input.focused {
                self.editor.refresh_find_matches();
            }
            return;
        }

        match self.active_pane {
            ActivePane::Preview if self.show_preview && !self.terminal_fullscreen => {
                let action = match cmd {
                    "copy" => Some(PreviewEditAction::Copy),
                    "cut" => Some(PreviewEditAction::Cut),
                    "paste" => Some(PreviewEditAction::Paste),
                    "select-all" => Some(PreviewEditAction::SelectAll),
                    _ => None,
                };
                if let Some(action) = action {
                    self.send_preview_edit_action(action);
                }
            }
            ActivePane::Editor if self.show_editor && !self.terminal_fullscreen => {
                self.apply_code_editor_action(cmd, tx);
            }
            _ => match cmd {
                "copy" => {
                    if let Some(sel) = self.terminals.selected_text() {
                        tx.copy(sel);
                    }
                }
                "paste" => {
                    tx.read_clipboard(|s: &mut AppState, content, _| {
                        let txt = content.text();
                        if !txt.is_empty() {
                            s.terminals.send_paste(txt);
                        }
                    });
                }
                "select-all" => self.terminals.select_all(),
                _ => {}
            },
        }
    }

    pub(crate) fn handle_preview_canvas_key(&mut self, event: &KeyEvent, _tx: &mut Tx) -> bool {
        if self.context_menu.is_some()
            || self.palette.open
            || self.attention_open
            || self.settings_open
        {
            return false;
        }
        let Some(id) = self.active_preview_id() else {
            return false;
        };
        if event.mods.cmd {
            let action = if event.is_command('c') {
                Some(PreviewEditAction::Copy)
            } else if event.is_command('x') {
                Some(PreviewEditAction::Cut)
            } else if event.is_command('v') {
                Some(PreviewEditAction::Paste)
            } else if event.is_command('a') {
                Some(PreviewEditAction::SelectAll)
            } else {
                None
            };
            if let Some(action) = action {
                self.send_preview_edit_action(action);
                return true;
            }
            return false;
        }

        let Some(spec) = key_event_to_preview_spec(event) else {
            return false;
        };
        if let Err(err) = self.previews.key_press(&id, &spec) {
            self.status_message = Some(err);
        }
        true
    }
}

fn key_event_to_preview_spec(event: &KeyEvent) -> Option<String> {
    let base = match &event.key {
        Key::Enter => "Enter".to_string(),
        Key::Tab => "Tab".to_string(),
        Key::Backspace => "Backspace".to_string(),
        Key::Escape => "Escape".to_string(),
        Key::Delete => "Delete".to_string(),
        Key::Home => "Home".to_string(),
        Key::End => "End".to_string(),
        Key::PageUp => "PageUp".to_string(),
        Key::PageDown => "PageDown".to_string(),
        Key::Left => "ArrowLeft".to_string(),
        Key::Up => "ArrowUp".to_string(),
        Key::Right => "ArrowRight".to_string(),
        Key::Down => "ArrowDown".to_string(),
        Key::Text(s) => {
            if s == " " {
                "Space".to_string()
            } else if s == "+" {
                "Plus".to_string()
            } else if s.chars().count() == 1 {
                s.clone()
            } else {
                return None;
            }
        }
        _ => return None,
    };
    let mut parts = Vec::new();
    if event.mods.shift && !matches!(&event.key, Key::Text(_)) {
        parts.push("Shift");
    }
    if event.mods.ctrl {
        parts.push("Ctrl");
    }
    if event.mods.alt {
        parts.push("Alt");
    }
    if parts.is_empty() {
        Some(base)
    } else {
        parts.push(&base);
        Some(parts.join("+"))
    }
}

pub(crate) fn resolve_core_agent_bin() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("SELT_CORE_BIN") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let exe = std::env::current_exe().ok()?;
    let sibling = exe.parent()?.join("selt-agent");
    sibling.is_file().then_some(sibling)
}

impl AppState {
    pub(crate) fn spawn_default_shell(&mut self) {
        let cwd = self.default_terminal_cwd();
        match self.terminals.spawn_shell(cwd) {
            Ok(id) => {
                self.show_terminal = true;
                self.active_pane = ActivePane::Terminal;
                self.terminal_fullscreen = false;
                self.status_message = Some(format!("Opened {id}"));
                crate::terminal_chooser::save_active_roster(self);
            }
            Err(err) => {
                self.status_message = Some(format!("Terminal failed: {err}"));
            }
        }
    }

    pub(crate) fn spawn_core_agent(&mut self) {
        self.spawn_core_agent_with_resume(None, None, true);
    }

    pub(crate) fn spawn_core_agent_with_resume(
        &mut self,
        resume_session_id: Option<String>,
        resume_session_file: Option<PathBuf>,
        persist_roster: bool,
    ) {
        let Some(bin) = resolve_core_agent_bin() else {
            self.status_message = Some(
                "Could not locate selt-agent binary (build selt-agent or set SELT_CORE_BIN)"
                    .to_string(),
            );
            return;
        };
        let cwd = self.default_terminal_cwd();
        let proj_key = if self.workspace.active_project().is_some() {
            self.active_project_key()
        } else {
            sanitize_session_dir(&cwd.to_string_lossy())
        };
        static SESSION_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let session_id = resume_session_id.unwrap_or_else(|| {
            let seq = SESSION_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or(0);
            format!("core-{}-{ms}-{seq}", std::process::id())
        });
        let session_file = resume_session_file.or_else(|| {
            std::env::var_os("HOME")
                .filter(|h| !h.is_empty())
                .map(|home| {
                    PathBuf::from(home)
                        .join(".selt")
                        .join("agent-sessions")
                        .join(proj_key)
                        .join(&session_id)
                        .join("current")
                        .join("session.jsonl")
                })
        });
        let mut extra_env = Vec::new();
        if let Some(ref file) = session_file {
            extra_env.push((
                "SELT_CORE_SESSION_FILE".to_string(),
                file.to_string_lossy().into_owned(),
            ));
            if file.is_file() {
                extra_env.push(("SELT_CORE_RESUME".to_string(), "1".to_string()));
            }
        }

        let args = vec!["--cwd".to_string(), cwd.to_string_lossy().into_owned()];
        match self.terminals.spawn_agent(
            cwd,
            bin.to_string_lossy().into_owned(),
            args,
            extra_env,
            Some(session_id),
            session_file,
        ) {
            Ok(id) => {
                self.show_terminal = true;
                self.active_pane = ActivePane::Terminal;
                self.terminal_fullscreen = false;
                self.status_message = Some(format!("Opened Agent (core) · {id}"));
                if persist_roster {
                    crate::terminal_chooser::save_active_roster(self);
                }
            }
            Err(err) => {
                self.status_message = Some(format!("Agent (core) failed: {err}"));
            }
        }
    }

    pub(crate) fn apply_agent_edited_paths(&mut self) {
        let edited = self.terminals.take_edited_paths();
        if edited.is_empty() {
            return;
        }
        let Some(root) = self.active_root() else {
            return;
        };
        let canon_root = std::fs::canonicalize(&root).unwrap_or(root.clone());
        let mut refreshed_tree = false;

        for raw_path in edited {
            let abs = if raw_path.is_absolute() {
                raw_path
            } else {
                canon_root.join(&raw_path)
            };
            let canon_file = std::fs::canonicalize(&abs).unwrap_or(abs);
            let Ok(rel_os) = canon_file
                .strip_prefix(&canon_root)
                .or_else(|_| canon_file.strip_prefix(&root))
            else {
                continue;
            };
            let rel = rel_os.to_string_lossy().replace('\\', "/");
            if rel.is_empty() || !canon_file.is_file() {
                continue;
            }
            refreshed_tree = true;
            if let Some(tab) = self.editor.tabs.iter().find(|t| t.rel_path == rel) {
                if !tab.dirty
                    && let Ok(text) = WorkspaceManager::read_text_file(&root, &rel)
                {
                    self.editor.apply_disk_change(&rel, &text);
                }
            } else {
                self.open_file(&rel, true);
            }
        }
        if refreshed_tree {
            self.refresh_tree();
        }
    }
}
