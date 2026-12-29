//! Per-project editor tab isolation, debounced draft writes, and unsaved
//! changes confirmation modal (`v0.1.80:shared/unsaved-close.ts`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use rune::tok::{TextStyle, radius, space, type_};
use rune::{Cursor, El, TextEdit, Tx, col, el, row, spacer, text};
use selt_editor::model::EditorContent;
use selt_editor::tabs::EditorState;
use selt_runtime::workspace::WorkspaceManager;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::explorer_content::ExplorerContentState;
use crate::explorer_kbd::ExplorerKbdState;
use crate::theme::SeltPalette;

pub(crate) use selt_shared::project_keys::GENERAL_WORKSPACE_KEY;
const DRAFT_DEBOUNCE_MS: u64 = 1500;

pub(crate) struct ProjectUiState {
    pub(crate) show_explorer: bool,
    pub(crate) right_pane: RightPane,
    pub(crate) expanded_dirs: HashSet<String>,
    pub(crate) explorer_scroll_y: f32,
    pub(crate) explorer_filter: TextEdit,
    pub(crate) explorer_kbd: ExplorerKbdState,
    pub(crate) explorer_content: ExplorerContentState,
    pub(crate) preview_url_input: TextEdit,
    pub(crate) preview_note_input: TextEdit,
    pub(crate) preview_errors_note_input: TextEdit,
    pub(crate) preview_errors_open: bool,
    pub(crate) preview_drawer_filter: TextEdit,
    pub(crate) right_pane_expanded_hid_terminal: bool,
}

impl Default for ProjectUiState {
    fn default() -> Self {
        Self {
            show_explorer: false,
            right_pane: RightPane::None,
            expanded_dirs: HashSet::new(),
            explorer_scroll_y: 0.0,
            explorer_filter: TextEdit::new(""),
            explorer_kbd: ExplorerKbdState::default(),
            explorer_content: ExplorerContentState::default(),
            preview_url_input: TextEdit::new("http://localhost:3000"),
            preview_note_input: TextEdit::new(""),
            preview_errors_note_input: TextEdit::new(""),
            preview_errors_open: false,
            preview_drawer_filter: TextEdit::new(""),
            right_pane_expanded_hid_terminal: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingUnsavedAction {
    Tab { index: usize },
    OtherTabs { keep: usize },
    TabsLeft { idx: usize },
    TabsRight { idx: usize },
    AllTabs,
    Project { index: usize },
    Window,
    UpdateRestart,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingUnsavedPrompt {
    pub(crate) action: PendingUnsavedAction,
    pub(crate) dirty_paths: Vec<String>,
    pub(crate) project_index: Option<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct PendingDraftWrite {
    pub(crate) storage_key: String,
    pub(crate) rel_path: String,
    pub(crate) text: Option<String>,
    pub(crate) queued_at: Instant,
}

impl AppState {
    pub(crate) fn active_editor_key(&self) -> String {
        self.workspace
            .active_project()
            .map(|p| p.storage_key.clone())
            .unwrap_or_else(|| GENERAL_WORKSPACE_KEY.to_string())
    }

    pub(crate) fn refresh_after_project_switch(&mut self, restore_roster: bool) {
        if self.subagent_inspector.open || self.active_modal == ActiveModal::SubagentInspector {
            self.subagent_inspector.close();
            if self.active_modal == ActiveModal::SubagentInspector {
                self.active_modal = ActiveModal::None;
            }
        }
        self.sync_terminal_review_scopes();
        self.refresh_detected_verify_command();
        if self.active_root().is_some() {
            self.refresh_active_branch();
            self.refresh_git_review_status();
            self.refresh_tree();
        } else {
            self.active_branch = None;
            self.cached_tree.clear();
        }
        self.refresh_project_permissions();
        self.refresh_settings_memories();
        if restore_roster {
            crate::terminal_chooser::sync_terminals_for_active_project(self);
        } else {
            let key = crate::terminal_chooser::active_roster_key(self);
            self.terminals.set_active_project(key.clone());
            self.shells.set_active_project(key);
        }
        crate::subagent_inspector::refresh_active_bg_job_counts(self);
        self.refresh_review_hunks();
        if self.right_pane == RightPane::PlanBoard && self.plan_board_ui.tasks.is_empty() {
            self.refresh_plan_board();
        } else {
            self.sync_plan_scheduler();
        }
    }

    /// Swap `self.editor` and per-project Files/Preview UI state with the newly active project
    /// so tabs, explorer filter/folders, and web previews never leak across projects.
    pub(crate) fn select_project_index(&mut self, idx: usize) {
        if self.workspace.set_active(idx) {
            self.swap_editor_for_active_project();
            self.refresh_after_project_switch(true);
            self.persist_preferences_if_healthy();
        }
    }

    pub(crate) fn select_general_workspace(&mut self) {
        self.workspace.clear_active();
        self.swap_editor_for_active_project();
        self.show_explorer = false;
        self.refresh_after_project_switch(true);
        self.persist_preferences_if_healthy();
    }

    /// Focus the terminal viewport immediately (or as soon as it mounts) when switching
    /// projects/tabs or creating a terminal so the user can type without an extra click.
    pub(crate) fn focus_terminal_if_visible(&mut self, tx: &mut Tx) {
        if self.show_terminal || self.terminal_fullscreen {
            self.active_pane = ActivePane::Terminal;
            if self.terminals.active_tab().is_some() {
                tx.focus_when_shown("terminal-viewport", false);
            }
        }
        crate::sync_external_inbox_wake(self, tx);
    }

    /// Reveal the left Agents pane if it was hidden and transfer keyboard focus to it
    /// (e.g. when launching a new agent from the Terminals pane or `Cmd+T`).
    pub(crate) fn reveal_and_focus_agent_pane(&mut self, tx: &mut Tx) {
        self.shells.find.query.focused = false;
        self.shells.cancel_tab_rename();
        if !self.show_terminal && !self.terminal_fullscreen {
            self.show_terminal = true;
            self.right_pane_expanded_hid_terminal = false;
            self.save_layout_prefs();
        }
        self.focus_terminal_if_visible(tx);
    }

    pub(crate) fn has_focused_text_input(&self) -> bool {
        let explorer_open = self.show_explorer && !self.terminal_fullscreen;
        let right_open = !self.terminal_fullscreen;
        let settings_open = self.active_modal == ActiveModal::Settings;
        let github_open = self.active_modal == ActiveModal::Github;
        let commit_open = self.active_modal == ActiveModal::Commit;
        let terminal_open = self.show_terminal || self.terminal_fullscreen;

        (explorer_open && self.explorer_filter.focused)
            || (explorer_open && self.new_entry_kind.is_some() && self.new_entry_input.focused)
            || (explorer_open && self.rename_target.is_some() && self.rename_input.focused)
            || (right_open
                && self.right_pane == RightPane::Preview
                && (self.preview_url_input.focused
                    || self.preview_note_input.focused
                    || (self.preview_errors_open && self.preview_errors_note_input.focused)
                    || (self.preview_errors_open && self.preview_drawer_filter.focused)))
            || (settings_open
                && (self.settings_search.focused
                    || (self.settings_tab == crate::settings::SettingsTab::AgentAlerts
                        && (self.perm_rule_input.focused
                            || (self.agent_models_ui.expanded_picker.is_some()
                                && self.agent_models_ui.search_input.focused)))
                    || (self.settings_tab == crate::settings::SettingsTab::Mcp
                        && match self.mcp_ui.sub_tab {
                            crate::settings_mcp_ops::McpSubTab::Catalog => {
                                self.mcp_ui.catalog_search.focused
                            }
                            crate::settings_mcp_ops::McpSubTab::Installed => {
                                self.mcp_ui.installed_search.focused
                                    || (self.mcp_ui.editing_token_for.is_some()
                                        && self.mcp_ui.token_input.is_focused())
                            }
                            crate::settings_mcp_ops::McpSubTab::Custom => {
                                self.mcp_ui.name_input.focused
                                    || self.mcp_ui.target_input.focused
                                    || if self.mcp_ui.custom_stdio {
                                        self.mcp_ui.custom_args_input.focused
                                    } else {
                                        self.mcp_ui.custom_token_input.is_focused()
                                    }
                            }
                        })
                    || (self.settings_tab == crate::settings::SettingsTab::Remote
                        && self.mcp_ui.companion.port_input.focused)))
            || (right_open
                && self.right_pane == RightPane::Checks
                && self.checks_ui.custom_command.focused)
            || (right_open
                && self.right_pane == RightPane::PlanBoard
                && (self.plan_board_ui.new_task_input.focused
                    || self.plan_board_ui.new_note_topic_input.focused
                    || self.plan_board_ui.new_note_input.focused))
            || self
                .schedules_ui
                .has_focused_input(right_open && self.right_pane == RightPane::Schedules)
            || (right_open
                && self.right_pane == RightPane::Worldlines
                && self.worldlines_ui.challenge_input.focused)
            || (github_open
                && (self.github_modal.ref_input.focused || self.github_modal.note_input.focused))
            || (commit_open
                && (self.commit_modal.subject_input.focused
                    || self.commit_modal.body_input.focused))
            || (terminal_open && self.terminals.find.open && self.terminals.find.query.focused)
            || (terminal_open
                && self.terminals.tab_rename.is_open()
                && self.terminals.tab_rename.edit.focused)
            || (self.palette.open && self.palette.query.focused)
            || (right_open
                && self.right_pane == RightPane::Shell
                && ((self.shells.find.open && self.shells.find.query.focused)
                    || (self.shells.tab_rename.is_open() && self.shells.tab_rename.edit.focused)))
            || (right_open
                && self.right_pane == RightPane::Editor
                && self.editor.find_open
                && self.editor.find_input.focused)
            || (right_open
                && self.right_pane == RightPane::Shell
                && ((self.shells.find.open && self.shells.find.query.focused)
                    || (self.shells.tab_rename.is_open() && self.shells.tab_rename.edit.focused)))
            || (right_open
                && self.right_pane == RightPane::Editor
                && self.editor.active_tab().is_some_and(|t| match &t.content {
                    EditorContent::Code { edit, .. } => edit.focused,
                    _ => false,
                }))
    }

    pub(crate) fn move_active_project(&mut self, delta: isize) {
        let Some(cur) = self.workspace.active_index() else {
            return;
        };
        let len = self.workspace.projects().len();
        if len <= 1 {
            return;
        }
        let target = (cur as isize + delta).clamp(0, (len - 1) as isize) as usize;
        if self.workspace.reorder_project(cur, target) {
            self.persist_preferences_if_healthy();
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

    pub(crate) fn set_preview_active_project(&mut self, project_key: String) {
        self.previews.set_active_project(project_key);
        self.sync_preview_visibility();
    }

    pub(crate) fn swap_editor_for_active_project(&mut self) {
        self.swap_editor_for_active_project_discarding(None);
    }

    pub(crate) fn swap_editor_for_active_project_discarding(&mut self, discard_key: Option<&str>) {
        if let Some(dk) = discard_key {
            self.project_editors.remove(dk);
            self.project_ui.remove(dk);
            self.plan_board_ui.project_tasks.remove(dk);
        }
        let next_key = self.active_editor_key();
        self.ensure_board_notes_loaded_for_project(&next_key);
        if self.editor_project_key == next_key {
            self.set_preview_active_project(next_key);
            return;
        }
        let prev_key = std::mem::replace(&mut self.editor_project_key, next_key.clone());
        let discard_prev = discard_key == Some(prev_key.as_str());
        let (next_plan_src, next_plan_tasks) = self
            .plan_board_ui
            .project_tasks
            .remove(&next_key)
            .unwrap_or((None, Vec::new()));
        let prev_plan_src = std::mem::replace(&mut self.plan_board_ui.source_file, next_plan_src);
        let prev_plan_tasks = std::mem::replace(&mut self.plan_board_ui.tasks, next_plan_tasks);
        if !discard_prev && (prev_plan_src.is_some() || !prev_plan_tasks.is_empty()) {
            self.plan_board_ui
                .project_tasks
                .insert(prev_key.clone(), (prev_plan_src, prev_plan_tasks));
        }
        let mut next_editor = self.project_editors.remove(&next_key).unwrap_or_default();
        if let Some(wake) = self.bg_wake.clone() {
            next_editor.set_waker(wake);
        }
        let prev_editor = std::mem::replace(&mut self.editor, next_editor);
        if !discard_prev {
            self.project_editors.insert(prev_key.clone(), prev_editor);
        }
        let _ = self.editor.poll_background();

        let next_ui = self.project_ui.remove(&next_key).unwrap_or_default();
        self.schedules_ui.blur_inputs();
        let prev_hid_terminal = std::mem::replace(
            &mut self.right_pane_expanded_hid_terminal,
            next_ui.right_pane_expanded_hid_terminal,
        );
        let prev_ui = ProjectUiState {
            show_explorer: std::mem::replace(&mut self.show_explorer, next_ui.show_explorer),
            right_pane: std::mem::replace(&mut self.right_pane, next_ui.right_pane),
            expanded_dirs: std::mem::replace(&mut self.expanded_dirs, next_ui.expanded_dirs),
            explorer_scroll_y: std::mem::replace(
                &mut self.explorer_scroll_y,
                next_ui.explorer_scroll_y,
            ),
            explorer_filter: std::mem::replace(&mut self.explorer_filter, next_ui.explorer_filter),
            explorer_kbd: std::mem::replace(&mut self.explorer_kbd, next_ui.explorer_kbd),
            explorer_content: std::mem::replace(
                &mut self.explorer_content,
                next_ui.explorer_content,
            ),
            preview_url_input: std::mem::replace(
                &mut self.preview_url_input,
                next_ui.preview_url_input,
            ),
            preview_note_input: std::mem::replace(
                &mut self.preview_note_input,
                next_ui.preview_note_input,
            ),
            preview_errors_note_input: std::mem::replace(
                &mut self.preview_errors_note_input,
                next_ui.preview_errors_note_input,
            ),
            preview_errors_open: std::mem::replace(
                &mut self.preview_errors_open,
                next_ui.preview_errors_open,
            ),
            preview_drawer_filter: std::mem::replace(
                &mut self.preview_drawer_filter,
                next_ui.preview_drawer_filter,
            ),
            right_pane_expanded_hid_terminal: prev_hid_terminal,
        };
        if !discard_prev {
            self.project_ui.insert(prev_key, prev_ui);
        }
        if prev_hid_terminal {
            self.show_terminal = true;
        }
        if self.right_pane_expanded_hid_terminal
            && matches!(
                self.right_pane,
                RightPane::Preview | RightPane::Editor | RightPane::Shell
            )
        {
            self.show_terminal = false;
        } else {
            self.right_pane_expanded_hid_terminal = false;
        }
        self.review_ui.terminal_id = None;
        self.review_ui.active_path = None;
        self.review_ui.snapshot_view = None;
        self.review_ui.cached_hunks.clear();
        self.review_ui.undo_revert = None;
        self.timeline_ui.selected_seq = None;
        self.timeline_ui.replaying = false;
        self.activity_ui.confirm_clear_files = false;
        self.new_entry_kind = None;
        self.rename_target = None;
        self.pending_delete = None;
        self.preview_inspect_drag = None;
        self.preview_synced_url = None;
        self.preview_confirm_clear_site = None;
        self.set_preview_active_project(next_key);
        if !self.show_terminal && !self.has_right_pane_open() {
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
        }
        let _ = self.sync_preview_pixels();
        self.apply_prefs_to_components();
    }

    pub(crate) fn queue_draft_update(
        &mut self,
        storage_key: String,
        rel_path: String,
        text: Option<String>,
    ) {
        let map_key = format!("{storage_key}::{rel_path}");
        self.pending_draft_writes.insert(
            map_key,
            PendingDraftWrite {
                storage_key,
                rel_path,
                text,
                queued_at: Instant::now(),
            },
        );
    }

    pub(crate) fn next_draft_flush_delay(&self) -> Option<Duration> {
        if self.pending_draft_writes.is_empty() {
            return None;
        }
        let now = Instant::now();
        let debounce = Duration::from_millis(DRAFT_DEBOUNCE_MS);
        let min_remaining = self
            .pending_draft_writes
            .values()
            .map(|w| debounce.saturating_sub(now.duration_since(w.queued_at)))
            .min()
            .unwrap_or(Duration::ZERO);
        Some(min_remaining.max(Duration::from_millis(16)))
    }

    pub(crate) fn save_draft_ordered(&mut self, storage_key: &str, rel_path: &str, body: &str) {
        if let Some(writer) = &self.bg_draft_writer {
            writer.save(
                storage_key.to_string(),
                rel_path.to_string(),
                body.to_string(),
            );
        } else if let Err(err) = self.drafts.save_draft(storage_key, rel_path, body) {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Draft save failed ({rel_path}): {err}"),
            );
        }
    }

    pub(crate) fn clear_draft_ordered(&self, storage_key: &str, rel_path: &str) {
        if let Some(writer) = &self.bg_draft_writer {
            writer.clear(storage_key.to_string(), rel_path.to_string());
        } else {
            let _ = self.drafts.clear_draft(storage_key, rel_path);
        }
    }

    pub(crate) fn flush_pending_drafts(&mut self, force: bool) -> bool {
        let mut flushed = false;
        if !self.pending_draft_writes.is_empty() {
            let now = Instant::now();
            let due: Vec<String> = self
                .pending_draft_writes
                .iter()
                .filter(|(_, w)| {
                    force
                        || now.duration_since(w.queued_at)
                            >= Duration::from_millis(DRAFT_DEBOUNCE_MS)
                })
                .map(|(k, _)| k.clone())
                .collect();
            if !due.is_empty() {
                for key in due {
                    if let Some(item) = self.pending_draft_writes.remove(&key) {
                        match item.text {
                            Some(body) => {
                                self.save_draft_ordered(&item.storage_key, &item.rel_path, &body);
                            }
                            None => {
                                self.clear_draft_ordered(&item.storage_key, &item.rel_path);
                            }
                        }
                    }
                }
                flushed = true;
            }
        }
        if force && let Some(writer) = &self.bg_draft_writer {
            writer.flush_sync();
        }
        flushed
    }

    pub(crate) fn request_close_editor_tab(&mut self, idx: usize) {
        let Some(tab) = self.editor.tabs.get(idx) else {
            return;
        };
        if tab.dirty {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::Tab { index: idx },
                dirty_paths: vec![tab.rel_path.clone()],
                project_index: self.workspace.active_index(),
            });
            return;
        }
        self.close_editor_tab_confirmed(idx);
    }

    pub(crate) fn request_close_other_editor_tabs(&mut self, keep: usize) {
        let dirty: Vec<String> = self
            .editor
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, t)| *i != keep && t.dirty)
            .map(|(_, t)| t.rel_path.clone())
            .collect();
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::OtherTabs { keep },
                dirty_paths: dirty,
                project_index: self.workspace.active_index(),
            });
            return;
        }
        self.close_other_editor_tabs_confirmed(keep);
    }

    pub(crate) fn request_close_tabs_left(&mut self, idx: usize) {
        let dirty: Vec<String> = self
            .editor
            .tabs
            .iter()
            .take(idx)
            .filter(|t| t.dirty)
            .map(|t| t.rel_path.clone())
            .collect();
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::TabsLeft { idx },
                dirty_paths: dirty,
                project_index: self.workspace.active_index(),
            });
            return;
        }
        self.close_tabs_range_confirmed(0..idx);
    }

    pub(crate) fn request_close_tabs_right(&mut self, idx: usize) {
        let start = (idx + 1).min(self.editor.tabs.len());
        let dirty: Vec<String> = self
            .editor
            .tabs
            .iter()
            .skip(start)
            .filter(|t| t.dirty)
            .map(|t| t.rel_path.clone())
            .collect();
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::TabsRight { idx },
                dirty_paths: dirty,
                project_index: self.workspace.active_index(),
            });
            return;
        }
        self.close_tabs_range_confirmed(start..self.editor.tabs.len());
    }

    pub(crate) fn request_close_all_tabs(&mut self) {
        let dirty = self.editor.dirty_paths();
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::AllTabs,
                dirty_paths: dirty,
                project_index: self.workspace.active_index(),
            });
            return;
        }
        self.close_tabs_range_confirmed(0..self.editor.tabs.len());
    }

    pub(crate) fn request_close_project(&mut self, idx: usize) {
        let Some(proj) = self.workspace.projects().get(idx).cloned() else {
            return;
        };
        let dirty = self.dirty_paths_for_project_key(&proj.storage_key);
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action: PendingUnsavedAction::Project { index: idx },
                dirty_paths: dirty,
                project_index: Some(idx),
            });
            return;
        }
        self.close_project_confirmed(idx);
    }

    pub(crate) fn prompt_unsaved_window_close_if_dirty(&mut self) -> bool {
        self.prompt_unsaved_all_projects_if_dirty(PendingUnsavedAction::Window)
    }

    pub(crate) fn prompt_unsaved_for_update_if_dirty(&mut self) -> bool {
        self.prompt_unsaved_all_projects_if_dirty(PendingUnsavedAction::UpdateRestart)
    }

    fn prompt_unsaved_all_projects_if_dirty(&mut self, action: PendingUnsavedAction) -> bool {
        let mut dirty = self.editor.dirty_paths();
        for ed in self.project_editors.values() {
            dirty.extend(ed.dirty_paths());
        }
        if !dirty.is_empty() {
            self.pending_unsaved = Some(PendingUnsavedPrompt {
                action,
                dirty_paths: dirty,
                project_index: self.workspace.active_index(),
            });
            return true;
        }
        false
    }

    pub(crate) fn request_close_window(&mut self, tx: &mut Tx) {
        if self.prompt_unsaved_window_close_if_dirty() {
            return;
        }
        let _ = self.flush_pending_drafts(true);
        self.save_layout_prefs();
        tx.quit();
    }

    pub(crate) fn dirty_paths_for_project_key(&self, storage_key: &str) -> Vec<String> {
        if self.editor_project_key == storage_key {
            self.editor.dirty_paths()
        } else {
            self.project_editors
                .get(storage_key)
                .map(EditorState::dirty_paths)
                .unwrap_or_default()
        }
    }

    pub(crate) fn resolve_unsaved_prompt(&mut self, save: bool, tx: &mut Tx) {
        let Some(prompt) = self.pending_unsaved.clone() else {
            return;
        };
        if save {
            let ok = match prompt.action {
                PendingUnsavedAction::Project { index } => self.save_project_dirty(index),
                PendingUnsavedAction::Window | PendingUnsavedAction::UpdateRestart => {
                    self.save_all_projects_dirty()
                }
                _ => self.save_specific_dirty_paths(&prompt.dirty_paths),
            };
            if !ok {
                return;
            }
        }
        self.pending_unsaved = None;
        match prompt.action {
            PendingUnsavedAction::Tab { index } => {
                self.close_editor_tab_confirmed(index);
                if self.right_pane == RightPane::None {
                    self.focus_terminal_if_visible(tx);
                }
            }
            PendingUnsavedAction::OtherTabs { keep } => {
                self.close_other_editor_tabs_confirmed(keep);
                if self.right_pane == RightPane::None {
                    self.focus_terminal_if_visible(tx);
                }
            }
            PendingUnsavedAction::TabsLeft { idx } => {
                self.close_tabs_range_confirmed(0..idx);
                if self.right_pane == RightPane::None {
                    self.focus_terminal_if_visible(tx);
                }
            }
            PendingUnsavedAction::TabsRight { idx } => {
                let start = (idx + 1).min(self.editor.tabs.len());
                self.close_tabs_range_confirmed(start..self.editor.tabs.len());
                if self.right_pane == RightPane::None {
                    self.focus_terminal_if_visible(tx);
                }
            }
            PendingUnsavedAction::AllTabs => {
                self.close_tabs_range_confirmed(0..self.editor.tabs.len());
                if self.right_pane == RightPane::None {
                    self.focus_terminal_if_visible(tx);
                }
            }
            PendingUnsavedAction::Project { index } => self.close_project_confirmed(index),
            PendingUnsavedAction::Window => {
                self.clear_all_discarded_drafts();
                let _ = self.flush_pending_drafts(true);
                self.save_layout_prefs();
                tx.quit();
            }
            PendingUnsavedAction::UpdateRestart => {
                self.finish_install_app_update(tx, !save);
            }
        }
    }

    fn save_specific_dirty_paths(&mut self, paths: &[String]) -> bool {
        let project = self
            .workspace
            .active_project()
            .map(|p| (p.root.clone(), p.storage_key.clone()));
        let res = save_paths_in_editor(
            &mut self.editor,
            &mut self.leases,
            &self.drafts,
            self.bg_draft_writer.as_ref(),
            &mut self.pending_draft_writes,
            &mut self.lsp,
            project.as_ref().map(|(r, k)| (r.as_path(), k.as_str())),
            paths,
        );
        match res {
            Ok(()) => true,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err);
                false
            }
        }
    }

    fn save_dirty_for_key(
        &mut self,
        key: &str,
        project: Option<(&std::path::Path, &str)>,
        dirty: &[String],
    ) -> Result<(), String> {
        if self.editor_project_key == key {
            save_paths_in_editor(
                &mut self.editor,
                &mut self.leases,
                &self.drafts,
                self.bg_draft_writer.as_ref(),
                &mut self.pending_draft_writes,
                &mut self.lsp,
                project,
                dirty,
            )
        } else if let Some(ed) = self.project_editors.get_mut(key) {
            save_paths_in_editor(
                ed,
                &mut self.leases,
                &self.drafts,
                self.bg_draft_writer.as_ref(),
                &mut self.pending_draft_writes,
                &mut self.lsp,
                project,
                dirty,
            )
        } else {
            Ok(())
        }
    }

    fn save_project_dirty(&mut self, project_idx: usize) -> bool {
        let Some(project) = self.workspace.projects().get(project_idx).cloned() else {
            return true;
        };
        let dirty = self.dirty_paths_for_project_key(&project.storage_key);
        if dirty.is_empty() {
            return true;
        }
        let proj_ref = Some((project.root.as_path(), project.storage_key.as_str()));
        match self.save_dirty_for_key(&project.storage_key, proj_ref, &dirty) {
            Ok(()) => true,
            Err(err) => {
                self.push_toast(crate::notifications::ToastTone::Error, err);
                false
            }
        }
    }

    fn save_all_projects_dirty(&mut self) -> bool {
        let projects: Vec<(PathBuf, String)> = self
            .workspace
            .projects()
            .iter()
            .map(|p| (p.root.clone(), p.storage_key.clone()))
            .collect();
        for (root, key) in projects {
            let dirty = self.dirty_paths_for_project_key(&key);
            if dirty.is_empty() {
                continue;
            }
            let proj_ref = Some((root.as_path(), key.as_str()));
            if let Err(err) = self.save_dirty_for_key(&key, proj_ref, &dirty) {
                self.push_toast(crate::notifications::ToastTone::Error, err);
                return false;
            }
        }
        // Also save dirty external tabs in the General ("No folder") workspace.
        let general_dirty = self.dirty_paths_for_project_key(GENERAL_WORKSPACE_KEY);
        if !general_dirty.is_empty()
            && let Err(err) = self.save_dirty_for_key(GENERAL_WORKSPACE_KEY, None, &general_dirty)
        {
            self.push_toast(crate::notifications::ToastTone::Error, err);
            return false;
        }
        true
    }

    pub(crate) fn clear_all_discarded_drafts(&mut self) {
        self.pending_draft_writes.clear();
        let active_key = self.editor_project_key.clone();
        for rel in self.editor.dirty_paths() {
            self.clear_draft_ordered(&active_key, &rel);
        }
        for (key, ed) in &self.project_editors {
            for rel in ed.dirty_paths() {
                self.clear_draft_ordered(key, &rel);
            }
        }
    }

    pub(crate) fn request_terminal_focus_if_unoccupied(&mut self) {
        if self.active_modal == ActiveModal::None
            && self.pending_unsaved.is_none()
            && !self.has_focused_text_input()
        {
            self.pending_focus_terminal = true;
        }
    }

    pub(crate) fn apply_editor_disk_deleted(&mut self, rel: &str) {
        let before = self.editor.tabs.len();
        self.editor.apply_disk_deleted(rel);
        if self.editor.tabs.len() < before
            && self.editor.tabs.is_empty()
            && self.right_pane == RightPane::Editor
        {
            self.close_right_pane_completely();
            self.save_layout_prefs();
            self.request_terminal_focus_if_unoccupied();
        }
    }

    pub(crate) fn close_editor_tab_confirmed(&mut self, idx: usize) {
        let before = self.editor.tabs.len();
        let closed = self.editor.close_tab(idx).into_iter().collect();
        self.finalize_closed_tabs(closed, self.editor.tabs.len() < before);
    }

    pub(crate) fn close_other_editor_tabs_confirmed(&mut self, keep: usize) {
        let before = self.editor.tabs.len();
        let closed = self.editor.close_other_tabs(keep);
        self.finalize_closed_tabs(closed, self.editor.tabs.len() < before);
    }

    pub(crate) fn close_tabs_range_confirmed(&mut self, range: std::ops::Range<usize>) {
        let before = self.editor.tabs.len();
        let closed = self.editor.close_tabs_range(range);
        self.finalize_closed_tabs(closed, self.editor.tabs.len() < before);
    }

    pub(crate) fn finalize_closed_tabs(
        &mut self,
        closed: Vec<(String, String)>,
        removed_any: bool,
    ) {
        if !closed.is_empty() {
            let key = self.editor_project_key.clone();
            let root = self.active_root();
            for (rel, lang) in closed {
                if std::path::Path::new(&rel).is_absolute() {
                    continue;
                }
                self.pending_draft_writes.remove(&format!("{key}::{rel}"));
                self.clear_draft_ordered(&key, &rel);
                if let Some(ref root) = root {
                    self.lsp.did_close(root, &rel, &lang);
                }
            }
        }
        if removed_any && self.editor.tabs.is_empty() && self.right_pane == RightPane::Editor {
            self.close_right_pane_completely();
            self.save_layout_prefs();
            self.request_terminal_focus_if_unoccupied();
        }
    }

    pub(crate) fn close_project_confirmed(&mut self, idx: usize) {
        let closed_key = self
            .workspace
            .projects()
            .get(idx)
            .map(|p| p.storage_key.clone());
        if let Some(proj) = self.workspace.projects().get(idx).cloned() {
            let key = proj.storage_key.clone();
            for rel in self.dirty_paths_for_project_key(&key) {
                self.clear_draft_ordered(&key, &rel);
            }
            let closed_terminals: Vec<crate::commands::TerminalCleanupInfo> = self
                .terminals
                .tabs
                .iter()
                .filter(|t| t.project_key == key)
                .map(crate::commands::TerminalCleanupInfo::from_tab)
                .collect();
            for info in &closed_terminals {
                self.cleanup_terminal_resources(info, false, false);
            }
            let lsp_closed_docs: Vec<(String, String)> = {
                let editor_ref = if self.editor_project_key == key {
                    Some(&self.editor)
                } else {
                    self.project_editors.get(&key)
                };
                editor_ref
                    .map(|ed| {
                        ed.tabs
                            .iter()
                            .filter(|t| {
                                !t.read_only && !std::path::Path::new(&t.rel_path).is_absolute()
                            })
                            .filter_map(|t| match &t.content {
                                EditorContent::Code { language, .. } => {
                                    Some((t.rel_path.clone(), language.clone()))
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default()
            };
            for (rel, lang) in lsp_closed_docs {
                self.lsp.did_close(&proj.root, &rel, &lang);
            }
            self.plan_board_ui
                .board_sessions
                .retain(|s| s.project_key != key);
            self.plan_board_ui
                .board_notes
                .retain(|n| n.project_key != key);
            self.plan_board_ui.loaded_note_projects.remove(&key);
            self.plan_board_ui.board_notes_load_errors.remove(&key);
            self.plan_board_ui.paused_collab_projects.remove(&key);
            self.plan_board_ui
                .pending_reviewer_spawns
                .retain(|(pk, _)| pk != &key);
            if let Some(srv) = &self.hook_server {
                srv.set_project_collab_paused(&key, false);
            }
            self.plan_board_ui.collab_grace_until.remove(&key);
            self.plan_board_ui
                .peer_exchanges
                .retain(|e| e.project_key != key);
            self.plan_board_ui
                .workers
                .retain(|_, w| w.project_key != key);
            self.plan_board_ui.project_claims.release_project(&key);
            self.remove_project_claims_snapshot(&key);
            self.terminals.close_project_tabs(&key);
            self.shells.close_project_tabs(&key);
            let closed_preview_ids: Vec<String> = self
                .previews
                .sessions()
                .iter()
                .filter(|s| s.state.project_id == key)
                .map(|s| s.state.preview_id.clone())
                .collect();
            for pid in closed_preview_ids {
                if let Some(waiters) = self.pending_cli_handoffs.remove(&pid) {
                    for (_, tx) in waiters {
                        let _ = tx.send(selt_runtime::cli_server::CliControlResponse::ok_data(
                            serde_json::json!({
                                "previewId": pid,
                                "decision": "cancel",
                                "reason": "project closed",
                                "openTabs": [],
                            }),
                        ));
                    }
                }
            }
            for (rpc_id, pending) in self.bg_preview_rpc.drain_for_project(&key) {
                self.previews.cancel_agent_rpc(rpc_id);
                pending.reply_err("Project closed");
            }
            self.previews.close_project_sessions(&key);
            self.project_ui.remove(&key);
            if self.editor_project_key == key {
                self.editor = EditorState::default();
                self.show_explorer = false;
                self.right_pane = RightPane::None;
                self.right_pane_expanded_hid_terminal = false;
                self.schedules_ui.blur_inputs();
                self.expanded_dirs.clear();
                self.explorer_scroll_y = 0.0;
                self.explorer_filter = TextEdit::new("");
                self.explorer_kbd.reset();
                self.explorer_content.clear();
                self.preview_url_input = TextEdit::new("http://localhost:3000");
                self.preview_note_input = TextEdit::new("");
                self.preview_errors_note_input = TextEdit::new("");
                self.preview_errors_open = false;
                self.preview_drawer_filter = TextEdit::new("");
            } else {
                self.project_editors.remove(&key);
                self.plan_board_ui.project_tasks.remove(&key);
            }
            self.pending_draft_writes
                .retain(|_, w| w.storage_key != key);
        }
        self.workspace.close_project(idx);
        self.swap_editor_for_active_project_discarding(closed_key.as_deref());
        self.sync_watcher_roots();
        self.refresh_after_project_switch(true);
        self.persist_preferences_if_healthy();
    }
}

fn write_external_file_preserving_mode(
    path: &std::path::Path,
    content: &[u8],
) -> Result<(), String> {
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::metadata(path)
            .ok()
            .map(|m| m.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let mode = None;
    selt_shared::durable_write::durable_atomic_write_with_mode(path, content, mode, true)
        .map_err(|err| err.to_string())
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn save_tabs_in_editor(
    editor: &mut EditorState,
    leases: &mut selt_runtime::leases::LeaseManager,
    drafts: &selt_runtime::drafts::DraftStore,
    bg_draft_writer: Option<&crate::bg_ops::BgDraftWriter>,
    pending_draft_writes: &mut HashMap<String, PendingDraftWrite>,
    lsp: &mut selt_runtime::lsp::LspManager,
    project: Option<(&std::path::Path, &str)>,
    to_save: Vec<(String, String, String)>,
) -> Result<(), String> {
    if to_save.is_empty() {
        return Ok(());
    }
    let (external_tabs, project_tabs): (Vec<_>, Vec<_>) = to_save
        .into_iter()
        .partition(|(p, _, _)| std::path::Path::new(p).is_absolute());
    for (abs_path, content, _) in external_tabs {
        write_external_file_preserving_mode(std::path::Path::new(&abs_path), content.as_bytes())
            .map_err(|err| format!("Save failed ({abs_path}): {err}"))?;
        editor.mark_saved(&abs_path, &content);
    }
    if project_tabs.is_empty() {
        return Ok(());
    }
    let Some((root, storage_key)) = project else {
        return Err("No active project folder for relative file save".to_string());
    };
    let lease = leases.acquire(root, "editor").map_err(|e| e.to_string())?;
    for (rel_path, content, language) in project_tabs {
        match WorkspaceManager::write_text_file(root, &rel_path, &content) {
            Ok(()) => {
                editor.mark_saved(&rel_path, &content);
                pending_draft_writes.remove(&format!("{storage_key}::{rel_path}"));
                if let Some(writer) = bg_draft_writer {
                    writer.clear(storage_key.to_string(), rel_path.clone());
                } else {
                    let _ = drafts.clear_draft(storage_key, &rel_path);
                }
                lsp.did_save(root, &rel_path, &language);
            }
            Err(err) => {
                leases.release(&lease);
                return Err(format!("Save failed ({rel_path}): {err}"));
            }
        }
    }
    leases.release(&lease);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn save_paths_in_editor(
    editor: &mut EditorState,
    leases: &mut selt_runtime::leases::LeaseManager,
    drafts: &selt_runtime::drafts::DraftStore,
    bg_draft_writer: Option<&crate::bg_ops::BgDraftWriter>,
    pending_draft_writes: &mut HashMap<String, PendingDraftWrite>,
    lsp: &mut selt_runtime::lsp::LspManager,
    project: Option<(&std::path::Path, &str)>,
    paths: &[String],
) -> Result<(), String> {
    let to_save: Vec<(String, String, String)> = editor
        .tabs
        .iter()
        .filter(|t| t.dirty && !t.read_only && paths.contains(&t.rel_path))
        .filter_map(|t| match &t.content {
            EditorContent::Code { edit, language, .. } => {
                Some((t.rel_path.clone(), edit.text.clone(), language.clone()))
            }
            _ => None,
        })
        .collect();
    save_tabs_in_editor(
        editor,
        leases,
        drafts,
        bg_draft_writer,
        pending_draft_writes,
        lsp,
        project,
        to_save,
    )
}

pub(crate) fn unsaved_confirm_overlay(state: &AppState, p: SeltPalette) -> Option<El> {
    let prompt = state.pending_unsaved.as_ref()?;
    let count = prompt.dirty_paths.len();
    let title = "Save unsaved changes?";
    let subtitle = if count == 1 {
        "1 file".to_string()
    } else {
        format!("{count} files")
    };
    let body = if prompt.action == PendingUnsavedAction::UpdateRestart {
        "Save or discard your changes before restarting Selt to apply the update."
    } else {
        "Your changes will be lost if you don't save them."
    };

    let header = row()
        .key("unsaved-modal-header")
        .w_full()
        .h(42.0)
        .px(16.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border.alpha(0.55))
        .child(
            text(title)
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
                .font(TextStyle::new(12.0, 400.0))
                .color(p.text_dim)
                .min_w(0.0)
                .truncate(),
        )
        .child(spacer())
        .child(
            el().key("unsaved-close-btn")
                .role("button")
                .label("Close unsaved changes dialog")
                .focusable(true)
                .size(24.0, 24.0)
                .shrink_by(0.0)
                .center()
                .radius(6.0)
                .cursor(Cursor::Pointer)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.pending_unsaved = None)
                .child(
                    text("×")
                        .font(TextStyle::new(15.0, 400.0))
                        .color(p.text_dim)
                        .a11y_hidden(),
                ),
        );

    let mono = TextStyle::new(11.5, 400.0).mono();
    let mut file_list = col()
        .key("unsaved-file-list")
        .w_full()
        .min_w(0.0)
        .radius(radius::MD)
        .continuous_corners()
        .clip_rounded(radius::MD)
        .fill(p.bg_panel)
        .border(1.0, p.border.alpha(0.55));
    for (idx, path) in prompt.dirty_paths.iter().take(5).enumerate() {
        if idx > 0 {
            file_list = file_list.child(
                el().key(format!("unsaved-file-sep-{idx}"))
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            );
        }
        file_list = file_list.child(
            row()
                .key(format!("unsaved-file-row-{idx}"))
                .w_full()
                .px(12.0)
                .py(7.0)
                .center_y()
                .gap(8.0)
                .child(
                    el().size(6.0, 6.0)
                        .shrink_by(0.0)
                        .radius(999.0)
                        .fill(p.yellow),
                )
                .child(
                    text(path.clone())
                        .font(mono)
                        .color(p.text.alpha(0.92))
                        .min_w(0.0)
                        .truncate(),
                ),
        );
    }
    if count > 5 {
        file_list = file_list
            .child(
                el().key("unsaved-file-more-sep")
                    .w_full()
                    .h(1.0)
                    .fill(p.border.alpha(0.45)),
            )
            .child(
                el().key("unsaved-file-more")
                    .w_full()
                    .px(12.0)
                    .py(6.0)
                    .child(
                        text(format!("+{} more", count - 5))
                            .font(TextStyle::new(11.5, 400.0))
                            .color(p.text_dim),
                    ),
            );
    }

    let footer = row()
        .key("unsaved-modal-footer")
        .w_full()
        .px(16.0)
        .py(12.0)
        .center_y()
        .gap(8.0)
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border.alpha(0.55))
        .child(spacer())
        .child(
            el().key("unsaved-cancel-btn")
                .role("button")
                .label("Cancel")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .on_press(|s: &mut AppState| s.pending_unsaved = None)
                .child(
                    text("Cancel")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        )
        .child(
            el().key("unsaved-discard-btn")
                .role("button")
                .label("Discard")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.red.alpha(0.14))
                .hover(p.red.alpha(0.24))
                .on_press(|s: &mut AppState, tx: &mut Tx| s.resolve_unsaved_prompt(false, tx))
                .child(
                    text("Discard")
                        .font(type_::LABEL)
                        .color(p.red)
                        .a11y_hidden(),
                ),
        )
        .child(
            el().key("unsaved-save-btn")
                .role("button")
                .label("Save")
                .focusable(true)
                .h(28.0)
                .px(space::S3)
                .center()
                .radius(radius::SM)
                .cursor(Cursor::Pointer)
                .fill(p.accent.alpha(0.18))
                .hover(p.accent.alpha(0.28))
                .on_press(|s: &mut AppState, tx: &mut Tx| s.resolve_unsaved_prompt(true, tx))
                .child(
                    text("Save")
                        .font(type_::LABEL)
                        .color(p.accent)
                        .a11y_hidden(),
                ),
        );

    let card = col()
        .key("unsaved-confirm-modal")
        .role("dialog")
        .label("Unsaved changes")
        .w(440.0)
        .radius(radius::LG)
        .continuous_corners()
        .clip_rounded(radius::LG)
        .fill(p.bg)
        .border(1.0, p.border)
        .child(header)
        .child(
            col()
                .key("unsaved-modal-body")
                .w_full()
                .padding(16.0)
                .gap(12.0)
                .child(
                    text(body)
                        .font(TextStyle::new(12.5, 400.0))
                        .color(p.text_dim)
                        .wrap_anywhere(),
                )
                .child(file_list),
        )
        .child(footer);

    Some(
        el().key("unsaved-confirm-backdrop")
            .absolute(0.0, 0.0)
            .w_full()
            .h_full()
            .center()
            .fill(p.bg.alpha(0.65))
            .child(
                card.modal_tx(true, |s: &mut AppState, _| s.pending_unsaved = None)
                    .modal_scope("app-modal-host"),
            ),
    )
}

pub(crate) fn empty_project_editors() -> HashMap<String, EditorState> {
    HashMap::new()
}
