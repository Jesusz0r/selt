//! Application command execution, project cycling, and multi-file save helpers.

use rune::{TextEdit, Tx};
use selt_editor::model::EditorContent;
use selt_runtime::workspace::WorkspaceManager;
use selt_terminal::state::TerminalLayout;

use crate::app::AppState;
use crate::explorer::NewEntryKind;
use crate::palette::PaletteMode;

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
            self.refresh_active_branch();
            self.refresh_tree();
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

    pub(crate) fn start_new_entry(&mut self, kind: NewEntryKind) {
        self.terminal_fullscreen = false;
        self.show_explorer = true;
        self.new_entry_kind = Some(kind);
        self.new_entry_input = TextEdit::new("");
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
            "new-file" => self.start_new_entry(NewEntryKind::File),
            "new-folder" => self.start_new_entry(NewEntryKind::Folder),
            "next-project" => self.cycle_project(1),
            "previous-project" => self.cycle_project(-1),
            "quick-open" => {
                let root = self.active_root();
                self.palette
                    .open_with(PaletteMode::QuickOpen, root.as_deref());
            }
            "content-search" => {
                let root = self.active_root();
                self.palette
                    .open_with(PaletteMode::ContentSearch, root.as_deref());
            }
            "command-palette" => {
                let root = self.active_root();
                self.palette
                    .open_with(PaletteMode::Commands, root.as_deref());
            }
            "open-folder" => {
                tx.open_folder(
                    rune::FileDialogOptions {
                        title: "Open project folder".into(),
                        ..Default::default()
                    },
                    |state: &mut AppState, result, _tx| {
                        if let Ok(Some(path)) = result {
                            let _ = state.open_project_dir(&path);
                        }
                    },
                );
            }
            "refresh" => self.refresh_tree(),
            "new-terminal" => {
                let cwd = self.default_terminal_cwd();
                match self.terminals.spawn_shell(cwd) {
                    Ok(id) => {
                        self.show_terminal = true;
                        self.status_message = Some(format!("Opened {id}"));
                    }
                    Err(err) => {
                        self.status_message = Some(format!("Terminal failed: {err}"));
                    }
                }
            }
            "close-terminal" => {
                if let Some(idx) = self.terminals.active {
                    self.terminals.close_tab(idx);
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
                if self.previews.active_session().is_none()
                    && self.preview_url_input.text.trim().is_empty()
                {
                    self.preview_url_input.text = "http://localhost:3000".into();
                }
            }
            _ => {
                self.status_message = Some(format!("Command: {cmd}"));
            }
        }
    }
}
