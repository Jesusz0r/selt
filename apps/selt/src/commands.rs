//! Application command execution, project cycling, and multi-file save helpers.

use rune::{Key, KeyEvent, TextEdit, Tx};
use selt_editor::model::EditorContent;
use selt_runtime::session_search::{SessionHit, resolve_session_resume_file};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::web_preview::PreviewEditAction;
use selt_terminal::state::TerminalLayout;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::explorer::NewEntryKind;
use crate::palette::{PaletteItem, PaletteMode};

pub(crate) fn resolve_sessions_root_for_project(
    data_dir: &std::path::Path,
    proj_key: &str,
) -> std::path::PathBuf {
    let data_sessions = data_dir.join("agent-sessions").join(proj_key);
    if data_sessions.is_dir() {
        return data_sessions;
    }
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(|home| {
            std::path::PathBuf::from(home)
                .join(".selt")
                .join("agent-sessions")
                .join(proj_key)
        })
        .unwrap_or(data_sessions)
}

pub(crate) struct TerminalCleanupInfo {
    pub(crate) tid: String,
    pub(crate) project_key: String,
    pub(crate) session_id: Option<String>,
    pub(crate) session_file: Option<std::path::PathBuf>,
}

impl TerminalCleanupInfo {
    pub(crate) fn from_tab(tab: &selt_terminal::state::TerminalTab) -> Self {
        let (session_id, session_file) = match &tab.kind {
            selt_terminal::state::TerminalTabKind::Agent {
                session_id,
                session_file,
            } => (session_id.clone(), session_file.clone()),
            selt_terminal::state::TerminalTabKind::ExternalCli { session_id, .. } => {
                (session_id.clone(), None)
            }
            selt_terminal::state::TerminalTabKind::Shell { .. } => (None, None),
        };
        Self {
            tid: tab.id.clone(),
            project_key: tab.project_key.clone(),
            session_id,
            session_file,
        }
    }
}

impl AppState {
    pub(crate) fn save_all_files(&mut self) {
        let dirty_tabs: Vec<(String, String, String)> = self
            .editor
            .tabs
            .iter()
            .filter(|t| t.dirty && !t.read_only)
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
        let project = self
            .workspace
            .active_project()
            .map(|p| (p.root.clone(), p.storage_key.clone()));
        if let Err(err) = crate::unsaved::save_tabs_in_editor(
            &mut self.editor,
            &mut self.leases,
            &self.drafts,
            self.bg_draft_writer.as_ref(),
            &mut self.pending_draft_writes,
            &mut self.lsp,
            project.as_ref().map(|(r, k)| (r.as_path(), k.as_str())),
            dirty_tabs,
        ) {
            self.push_toast(crate::notifications::ToastTone::Error, err);
        }
    }

    pub(crate) fn toggle_terminal_fullscreen(&mut self) {
        let next = !self.terminal_fullscreen;
        if next {
            self.show_terminal = true;
            self.right_pane_expanded_hid_terminal = false;
            self.active_pane = ActivePane::Terminal;
            if matches!(
                self.active_modal,
                ActiveModal::Attention | ActiveModal::Settings | ActiveModal::SubagentInspector
            ) {
                self.close_active_modal();
            }
        }
        self.set_terminal_fullscreen(next);
    }

    pub(crate) fn minimize_terminal(&mut self) {
        self.terminals.end_selection_drag();
        if self.terminal_fullscreen {
            self.set_terminal_fullscreen(false);
            return;
        }
        self.show_terminal = false;
        if !self.has_right_pane_open() {
            self.set_right_pane(RightPane::Editor);
        }
        self.active_pane = match self.right_pane {
            RightPane::Preview => ActivePane::Preview,
            RightPane::Shell => ActivePane::Shell,
            _ => ActivePane::Editor,
        };
        self.save_layout_prefs();
    }

    pub(crate) fn minimize_editor(&mut self) {
        self.close_right_pane_completely();
        self.save_layout_prefs();
    }

    pub(crate) fn set_terminal_layout(&mut self, layout: TerminalLayout) {
        self.set_terminal_fullscreen(false);
        self.terminals.layout = layout;
        self.split_ratio = 0.50;
        self.save_layout_prefs();
    }

    pub(crate) fn has_right_pane_open(&self) -> bool {
        self.right_pane != RightPane::None
    }

    pub(crate) fn set_right_pane(&mut self, pane: RightPane) {
        if self.right_pane != pane {
            if self.right_pane_expanded_hid_terminal {
                self.show_terminal = true;
                self.right_pane_expanded_hid_terminal = false;
            }
            match self.right_pane {
                RightPane::Schedules => self.schedules_ui.blur_inputs(),
                RightPane::Preview => {
                    self.preview_url_input.focused = false;
                    self.preview_note_input.focused = false;
                    self.preview_errors_note_input.focused = false;
                    self.preview_drawer_filter.focused = false;
                    self.preview_confirm_clear_site = None;
                    self.preview_inspect_drag = None;
                }
                RightPane::Checks => {
                    self.checks_ui.custom_command.focused = false;
                }
                RightPane::PlanBoard => {
                    self.plan_board_ui.new_task_input.focused = false;
                    self.plan_board_ui.new_note_topic_input.focused = false;
                    self.plan_board_ui.new_note_input.focused = false;
                }
                RightPane::Worldlines => {
                    self.worldlines_ui.challenge_input.focused = false;
                }
                RightPane::Editor => {
                    self.editor.find_input.focused = false;
                    if let Some(edit) = self.editor.active_text_edit_any_mut() {
                        edit.focused = false;
                    }
                }
                RightPane::Shell => {
                    self.shells.find.query.focused = false;
                    self.shells.tab_rename.edit.focused = false;
                    self.shells.end_selection_drag();
                }
                RightPane::None | RightPane::Review => {}
            }
        }
        self.right_pane = pane;
        self.previews
            .sync_tab_visibility(pane == RightPane::Preview && !self.terminal_fullscreen);
    }

    pub(crate) fn spawn_right_shell(&mut self, tx: &mut Tx) {
        let _ = self.spawn_right_shell_path(selt_runtime::terminal::default_shell(), tx);
    }

    pub(crate) fn spawn_right_shell_path(&mut self, shell: String, tx: &mut Tx) -> bool {
        let key = self.active_project_key();
        self.shells.set_active_project(key);
        let cwd = self.default_terminal_cwd();
        let env = self.cli_env_vars();
        match self.shells.spawn_shell_path_with_env(cwd, shell, env) {
            Ok(_id) => {
                self.terminals.find.query.focused = false;
                self.terminals.cancel_tab_rename();
                self.shells.find.query.focused = false;
                self.shells.cancel_tab_rename();
                self.set_terminal_fullscreen(false);
                self.set_right_pane(RightPane::Shell);
                self.active_pane = ActivePane::Shell;
                tx.focus_when_shown("shell-terminal-viewport", false);
                self.save_layout_prefs();
                true
            }
            Err(err) => {
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Terminal failed: {err}"),
                );
                false
            }
        }
    }

    pub(crate) fn open_terminal_chooser(
        &mut self,
        mode: crate::terminal_chooser::ChooserMode,
        tx: &mut Tx,
    ) {
        self.context_menu = None;
        if self.active_modal == ActiveModal::TerminalChooser
            && self.terminal_chooser.open
            && self.terminal_chooser.mode == mode
        {
            crate::terminal_chooser::close_chooser_and_restore_focus(self, tx);
        } else {
            self.set_active_modal(ActiveModal::TerminalChooser);
            match mode {
                crate::terminal_chooser::ChooserMode::Agents => self.terminal_chooser.open(),
                crate::terminal_chooser::ChooserMode::Shells => self.terminal_chooser.open_shells(),
            }
            tx.focus("terminal-chooser", false);
        }
    }

    pub(crate) fn open_subagent_inspector(&mut self, tx: &mut Tx) {
        self.context_menu = None;
        if self.active_modal == ActiveModal::SubagentInspector && self.subagent_inspector.open {
            crate::subagent_inspector::close_inspector_and_restore_focus(self, tx);
        } else {
            self.sync_active_pane_from_focus();
            let origin = self.active_pane;
            self.set_active_modal(ActiveModal::SubagentInspector);
            self.subagent_inspector.open_fresh(origin);
            crate::subagent_inspector::refresh_inspector_list(self);
            tx.focus("subagent-inspector", false);
        }
    }

    pub(crate) fn open_right_shell_pane(&mut self, tx: &mut Tx) {
        let key = self.active_project_key();
        self.shells.set_active_project(key);
        if self.shells.visible_tab_indices().is_empty() {
            self.spawn_right_shell(tx);
            return;
        }
        self.set_terminal_fullscreen(false);
        self.set_right_pane(RightPane::Shell);
        self.active_pane = ActivePane::Shell;
        tx.focus_when_shown("shell-terminal-viewport", false);
        self.save_layout_prefs();
    }

    pub(crate) fn toggle_right_rail_pane(&mut self, pane: RightPane, tx: &mut Tx) {
        if !self.terminal_fullscreen && self.right_pane == pane {
            self.close_right_pane_completely();
            self.save_layout_prefs();
            self.focus_terminal_if_visible(tx);
            return;
        }
        match pane {
            RightPane::Editor => {
                self.set_terminal_fullscreen(false);
                self.set_right_pane(RightPane::Editor);
                self.active_pane = ActivePane::Editor;
            }
            RightPane::Preview => {
                self.run_command("open-web-preview", tx);
                self.previews.sync_tab_visibility(true);
            }
            RightPane::Shell => {
                self.open_right_shell_pane(tx);
                return;
            }
            RightPane::PlanBoard => {
                self.open_plan_board_panel();
            }
            RightPane::Review => {
                self.open_review_for_active_terminal();
            }
            RightPane::Checks => {
                self.open_checks_panel();
            }
            RightPane::Worldlines => {
                self.open_worldlines_panel();
            }
            RightPane::Schedules => {
                self.open_schedules_panel();
            }
            RightPane::None => {
                self.close_right_pane_completely();
                self.save_layout_prefs();
                self.focus_terminal_if_visible(tx);
                return;
            }
        }
        self.save_layout_prefs();
    }

    /// Close the entire right-side pane (Checks, Plan Board, Worldlines, Review,
    /// Snapshot, Schedules, Preview, or Editor), leaving the terminal visible and active.
    pub(crate) fn close_right_pane_completely(&mut self) {
        self.set_right_pane(RightPane::None);
        self.right_pane_expanded_hid_terminal = false;
        self.review_ui.snapshot_view = None;
        self.review_ui.cached_hunks.clear();
        self.review_ui.cached_error = None;
        if !self.show_terminal {
            self.show_terminal = true;
        }
        self.active_pane = ActivePane::Terminal;
    }

    pub(crate) fn toggle_right_pane_expand(&mut self) {
        if self.show_terminal {
            self.show_terminal = false;
            self.right_pane_expanded_hid_terminal = true;
            self.active_pane = match self.right_pane {
                RightPane::Preview => ActivePane::Preview,
                RightPane::Shell => ActivePane::Shell,
                _ => ActivePane::Editor,
            };
        } else {
            self.show_terminal = true;
            self.right_pane_expanded_hid_terminal = false;
        }
        self.save_layout_prefs();
    }

    pub(crate) fn blur_settings_inputs(&mut self) {
        self.settings_search.focused = false;
        self.perm_rule_input.focused = false;
        self.mcp_ui.catalog_search.focused = false;
        self.mcp_ui.installed_search.focused = false;
        self.mcp_ui.name_input.focused = false;
        self.mcp_ui.target_input.focused = false;
        self.mcp_ui.custom_args_input.focused = false;
        self.mcp_ui.custom_token_input.set_focused(false);
        self.mcp_ui.token_input.set_focused(false);
        self.mcp_ui.companion.port_input.focused = false;
        self.expanded_sound_event = None;
        self.agent_models_ui.search_input.focused = false;
        self.agent_models_ui.expanded_picker = None;
    }

    pub(crate) fn handle_settings_escape(&mut self) {
        use crate::settings::SettingsTab;
        use crate::settings_mcp_ops::McpSubTab;

        if self.shortcut_recorder.command.is_some() {
            self.shortcut_recorder.command = None;
            self.shortcut_recorder.feedback = None;
        } else if self.settings_tab == SettingsTab::Mcp && self.mcp_ui.editing_token_for.is_some() {
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
            self.mcp_ui.token_input.set_focused(false);
        } else if self.confirm_clear_browser_data {
            self.confirm_clear_browser_data = false;
        } else if self.settings_tab == SettingsTab::Mcp && self.mcp_ui.bg_oauth_for.is_some() {
            self.cancel_mcp_oauth();
        } else if self.settings_tab == SettingsTab::AgentAlerts
            && self.agent_models_ui.expanded_picker.is_some()
        {
            if self.agent_models_ui.search_input.focused
                && !self.agent_models_ui.search_input.text.is_empty()
            {
                self.agent_models_ui
                    .search_input
                    .replace_text(String::new());
            } else {
                self.agent_models_ui.expanded_picker = None;
                self.agent_models_ui.search_input.focused = false;
            }
        } else if self.settings_tab == SettingsTab::AgentAlerts
            && self.expanded_sound_event.is_some()
        {
            self.expanded_sound_event = None;
        } else if self.settings_search.focused && !self.settings_search.text.is_empty() {
            self.settings_search.replace_text(String::new());
        } else if self.settings_tab == SettingsTab::Mcp
            && self.mcp_ui.sub_tab == McpSubTab::Catalog
            && self.mcp_ui.catalog_search.focused
            && !self.mcp_ui.catalog_search.text.is_empty()
        {
            self.mcp_ui.catalog_search.replace_text(String::new());
        } else if self.settings_tab == SettingsTab::Mcp
            && self.mcp_ui.sub_tab == McpSubTab::Installed
            && self.mcp_ui.installed_search.focused
            && !self.mcp_ui.installed_search.text.is_empty()
        {
            self.mcp_ui.installed_search.replace_text(String::new());
        } else {
            self.close_settings_modal();
        }
    }

    pub(crate) fn set_active_modal(&mut self, next: ActiveModal) {
        if self.active_modal == next {
            return;
        }
        match self.active_modal {
            ActiveModal::Settings => {
                self.shortcut_recorder.command = None;
                self.shortcut_recorder.feedback = None;
                self.blur_settings_inputs();
            }
            ActiveModal::Palette => {
                self.palette.close();
            }
            ActiveModal::TerminalChooser => {
                self.terminal_chooser.close();
            }
            ActiveModal::SubagentInspector => {
                self.subagent_inspector.close();
            }
            ActiveModal::Github => {
                self.github_modal.ref_input.focused = false;
                self.github_modal.note_input.focused = false;
                self.github_modal.loading = false;
                self.github_intake_rx = None;
            }
            ActiveModal::Commit => {
                self.commit_modal.subject_input.focused = false;
                self.commit_modal.body_input.focused = false;
                self.commit_modal.loading = false;
                self.commit_draft_rx = None;
            }
            ActiveModal::None | ActiveModal::Attention => {}
        }
        if next != ActiveModal::None {
            self.terminals.cancel_tab_rename();
            self.shells.cancel_tab_rename();
        }
        if self.active_modal == ActiveModal::Settings && next != ActiveModal::Settings {
            self.settings_search = TextEdit::new("");
            self.mcp_ui.editing_token_for = None;
            self.mcp_ui.token_input.clear_and_hide();
            self.mcp_ui.custom_token_input.clear_and_hide();
            self.mcp_ui.catalog_search = TextEdit::new("");
            self.mcp_ui.catalog_category = None;
            self.mcp_ui.installed_search = TextEdit::new("");
            self.mcp_ui.status = None;
            self.mcp_ui.status_is_load_error = false;
            self.mcp_ui.sub_tab_initialized = false;
            self.mcp_ui.bg_test_for = None;
            self.mcp_ui.bg_test_rx = None;
            self.cancel_mcp_oauth_silent();
        }
        self.confirm_clear_browser_data = false;
        self.active_modal = next;
    }

    pub(crate) fn close_active_modal(&mut self) {
        self.set_active_modal(ActiveModal::None);
    }

    pub(crate) fn close_settings_modal(&mut self) {
        if self.active_modal == ActiveModal::Settings {
            self.set_active_modal(ActiveModal::None);
        } else {
            self.shortcut_recorder.command = None;
        }
    }

    pub(crate) fn toggle_settings_modal(&mut self) {
        if self.active_modal == ActiveModal::Settings {
            self.close_settings_modal();
            return;
        }
        self.set_active_modal(ActiveModal::Settings);
        self.refresh_cli_install_status();
        self.refresh_mcp_inventory();
        self.refresh_project_permissions();
        self.refresh_settings_memories();
        self.refresh_companion_status();
        if self.settings_tab == crate::settings::SettingsTab::AgentAlerts {
            self.refresh_authenticated_model_catalogs(false);
        }
        if !cfg!(test) {
            selt_runtime::os_notify::refresh_os_notification_status();
        }
    }

    pub(crate) fn activate_terminal_tab(&mut self, idx: usize) {
        let clicked_id = self.terminals.tabs.get(idx).map(|t| t.id.as_str());
        if self.terminals.tab_rename.is_open()
            && self.terminals.tab_rename.target_tab_id.as_deref() != clicked_id
        {
            self.terminals.cancel_tab_rename();
        }
        self.terminals.activate_tab(idx);
        self.timeline_ui.selected_seq = None;
        self.timeline_ui.replaying = false;
        if let Some(tid) = self.terminals.active_tab().map(|t| t.id.clone()) {
            self.terminals.activity.clear_failure(&tid);
            self.clear_toasts_for_terminal(&tid);
            self.review_ui.terminal_id = self.worldlines.is_candidate_terminal(&tid).then_some(tid);
        } else {
            self.review_ui.terminal_id = None;
        }
        self.refresh_detected_verify_command();
        if self.right_pane == RightPane::Review {
            self.refresh_review_hunks();
        }
        if self.subagent_inspector.open {
            crate::subagent_inspector::refresh_inspector_list(self);
        } else {
            crate::subagent_inspector::refresh_active_bg_job_counts(self);
        }
    }

    pub(crate) fn cleanup_terminal_resources(
        &mut self,
        info: &TerminalCleanupInfo,
        persist_claims: bool,
        notify_handoff_parent: bool,
    ) -> bool {
        let tid = &info.tid;
        self.subagent_inspector.remove_terminal_bg_job_count(tid);
        let claim_info = info.session_id.as_ref().and_then(|sid| {
            self.session_claim_root(info.session_file.as_deref())
                .map(|root| (root, sid.clone()))
        });
        if let Some((root, sid)) = claim_info {
            selt_runtime::session_retention::SessionRetentionOwner::new(root).release_claim(&sid);
        }
        if let Some(srv) = &self.hook_server {
            srv.revoke(tid);
        }
        let notified_parent = if notify_handoff_parent {
            self.notify_handoff_parent_if_armed(tid, "closed")
        } else {
            false
        };
        self.plan_board_ui.expanded_session_file_ids.remove(tid);
        self.plan_board_ui
            .board_sessions
            .retain(|s| s.terminal_id != *tid);
        self.remove_session_peer_exchanges(tid);
        self.remove_session_board_notes(&info.project_key, tid, info.session_id.as_deref());
        self.plan_board_ui
            .pending_approvals
            .retain(|r| r.parent_terminal_id != *tid);
        self.plan_board_ui
            .pending_async_subagent_wakeups
            .retain(|(ptid, _, _)| ptid != tid);
        let worker_prefix = format!("{tid}:");
        let removed_wids: Vec<String> = self
            .plan_board_ui
            .workers
            .keys()
            .filter(|wid| wid.starts_with(&worker_prefix))
            .cloned()
            .collect();
        for wid in &removed_wids {
            self.plan_board_ui.workers.remove(wid);
        }
        let active_proj = self.active_project_key();
        let mut closed_participants: Vec<crate::session_messaging::ExitedPlanTaskParticipant> =
            Vec::new();
        for task in self.plan_board_ui.tasks.iter_mut() {
            if !removed_wids.is_empty()
                && task
                    .worker_id
                    .as_deref()
                    .is_some_and(|wid| removed_wids.iter().any(|r| r == wid))
            {
                task.worker_id = None;
                task.claimed = None;
                if task.state == selt_runtime::plan_board::PlanTaskState::Active {
                    task.state = selt_runtime::plan_board::PlanTaskState::Pending;
                }
            }
            let was_owner = task.owner_terminal_id.as_deref() == Some(tid.as_str());
            if was_owner {
                if task.state != selt_runtime::plan_board::PlanTaskState::Done
                    && let Some(ref task_id) = task.id
                {
                    closed_participants.push(crate::session_messaging::ExitedPlanTaskParticipant {
                        project_key: active_proj.clone(),
                        task_id: task_id.clone(),
                        task_text: task.text.clone(),
                        state: task.state,
                        role: "owner",
                    });
                }
                task.owner_terminal_id = None;
                task.owner_session_id = None;
                if task.state == selt_runtime::plan_board::PlanTaskState::Active {
                    task.state = selt_runtime::plan_board::PlanTaskState::Pending;
                    task.blocked_reason = None;
                }
            }
            if task.reviewer_terminal_id.as_deref() == Some(tid.as_str()) {
                if !was_owner
                    && task.state == selt_runtime::plan_board::PlanTaskState::Review
                    && let Some(ref task_id) = task.id
                {
                    closed_participants.push(crate::session_messaging::ExitedPlanTaskParticipant {
                        project_key: active_proj.clone(),
                        task_id: task_id.clone(),
                        task_text: task.text.clone(),
                        state: task.state,
                        role: "reviewer",
                    });
                }
                task.reviewer_terminal_id = None;
            }
        }
        for (proj_key, (_, tasks)) in self.plan_board_ui.project_tasks.iter_mut() {
            for task in tasks.iter_mut() {
                if !removed_wids.is_empty()
                    && task
                        .worker_id
                        .as_deref()
                        .is_some_and(|wid| removed_wids.iter().any(|r| r == wid))
                {
                    task.worker_id = None;
                    task.claimed = None;
                    if task.state == selt_runtime::plan_board::PlanTaskState::Active {
                        task.state = selt_runtime::plan_board::PlanTaskState::Pending;
                    }
                }
                let was_owner = task.owner_terminal_id.as_deref() == Some(tid.as_str());
                if was_owner {
                    if task.state != selt_runtime::plan_board::PlanTaskState::Done
                        && let Some(ref task_id) = task.id
                    {
                        closed_participants.push(
                            crate::session_messaging::ExitedPlanTaskParticipant {
                                project_key: proj_key.clone(),
                                task_id: task_id.clone(),
                                task_text: task.text.clone(),
                                state: task.state,
                                role: "owner",
                            },
                        );
                    }
                    task.owner_terminal_id = None;
                    task.owner_session_id = None;
                    if task.state == selt_runtime::plan_board::PlanTaskState::Active {
                        task.state = selt_runtime::plan_board::PlanTaskState::Pending;
                        task.blocked_reason = None;
                    }
                }
                if task.reviewer_terminal_id.as_deref() == Some(tid.as_str()) {
                    if !was_owner
                        && task.state == selt_runtime::plan_board::PlanTaskState::Review
                        && let Some(ref task_id) = task.id
                    {
                        closed_participants.push(
                            crate::session_messaging::ExitedPlanTaskParticipant {
                                project_key: proj_key.clone(),
                                task_id: task_id.clone(),
                                task_text: task.text.clone(),
                                state: task.state,
                                role: "reviewer",
                            },
                        );
                    }
                    task.reviewer_terminal_id = None;
                }
            }
        }
        self.clear_plan_wait_registration(tid);
        if !closed_participants.is_empty() {
            self.wake_plan_waiters_on_owner_exit(tid, "closed", &closed_participants);
        }
        self.plan_board_ui
            .recent_session_sends
            .retain(|(src, dst, _, _)| src != tid && dst != tid);
        self.set_external_no_progress_hops(tid, 0);
        self.plan_board_ui.terminal_edit_seq.remove(tid);
        self.plan_board_ui.terminal_recent_edit_paths.remove(tid);
        self.plan_board_ui
            .pair_acked_edit_seq
            .retain(|(a, b), _| a != tid && b != tid);
        self.plan_board_ui.external_inbox_on_disk.remove(tid);
        self.plan_board_ui.pending_inbox_writes.remove(tid);
        self.plan_board_ui
            .external_inbox_last_enqueued_at
            .remove(tid);
        self.plan_board_ui
            .external_deferred_settle_outcome
            .remove(tid);
        self.plan_board_ui.external_pending_delivery.remove(tid);
        self.plan_board_ui.external_drain_in_flight.remove(tid);
        self.plan_board_ui.external_pending_submits.remove(tid);
        self.plan_board_ui.terminal_tool_outcomes.remove(tid);
        self.plan_board_ui.external_handoff_touched.remove(tid);
        self.plan_board_ui.external_handoff_bash_checks.remove(tid);
        self.plan_board_ui.terminal_round_sidecar_offset.remove(tid);
        self.plan_board_ui
            .terminal_last_review_sidecar_offset
            .remove(tid);
        self.plan_board_ui
            .subagent_host
            .kill_owner_runs(tid, "parent terminal closed");
        let affected_claim_projects = self
            .plan_board_ui
            .project_claims
            .release_all_for_terminal(tid);
        self.plan_board_ui.delegated_usage_by_parent.remove(tid);
        if persist_claims {
            for pk in affected_claim_projects {
                self.persist_project_claims(&pk);
            }
        }
        self.release_agent_lease(tid);
        let is_worldline_tab = self.worldlines.is_candidate_terminal(tid);
        self.timeline.remove_terminal(tid);
        self.verify.remove_terminal(tid);
        if self.review_ui.terminal_id.as_deref() == Some(tid.as_str()) {
            if is_worldline_tab {
                self.close_review_pane();
            } else {
                self.review_ui.terminal_id = None;
            }
        }
        if let Some(events_dir) = self.terminals.events_dir().cloned() {
            let tid_owned = tid.clone();
            if self.bg_wake.is_some() {
                let _ = std::thread::Builder::new()
                    .name("selt-events-cleanup".to_string())
                    .spawn(move || {
                        selt_shared::subagent_wire::clear_terminal_events_artifacts(
                            &events_dir,
                            &tid_owned,
                        );
                    });
            } else {
                selt_shared::subagent_wire::clear_terminal_events_artifacts(
                    &events_dir,
                    &tid_owned,
                );
            }
        }
        notified_parent
    }

    pub(crate) fn close_terminal_tab_by_index(&mut self, idx: usize) {
        let closed_proj_key = self.terminals.tabs.get(idx).map(|t| t.project_key.clone());
        let was_agent_or_cli = self.terminals.tabs.get(idx).is_some_and(|t| {
            !matches!(t.kind, selt_terminal::state::TerminalTabKind::Shell { .. })
        });
        let notified_parent = if let Some(tab) = self.terminals.tabs.get(idx) {
            let info = TerminalCleanupInfo::from_tab(tab);
            let notified = self.cleanup_terminal_resources(&info, true, true);
            self.sync_terminal_review_scopes();
            notified
        } else {
            false
        };
        self.terminals.close_tab(idx);
        if self.bg_wake.is_some()
            && let Some(events_dir) = self.terminals.events_dir().cloned()
        {
            let remaining_ext: Vec<String> = self
                .terminals
                .tabs
                .iter()
                .filter(|t| {
                    t.exited_code.is_none()
                        && matches!(
                            t.kind,
                            selt_terminal::state::TerminalTabKind::ExternalCli { .. }
                        )
                })
                .map(|t| t.id.clone())
                .collect();
            if !remaining_ext.is_empty() {
                let _ = std::thread::Builder::new()
                    .name("selt-ext-inbox-sweep".into())
                    .spawn(move || {
                        for other_tid in remaining_ext {
                            let _ = selt_shared::session_inbox::sweep_stale_session_inbox_claims(
                                &events_dir,
                                &other_tid,
                            );
                        }
                    });
            }
        }
        if self.right_pane == RightPane::Review {
            self.refresh_review_hunks();
        }
        if was_agent_or_cli
            && !notified_parent
            && let Some(ref proj_key) = closed_proj_key
        {
            self.maybe_cleanup_finished_project_collaboration(proj_key);
        }
        if let Some(proj_key) = closed_proj_key {
            crate::terminal_chooser::save_roster_for_project(self, &proj_key);
        } else {
            crate::terminal_chooser::save_active_roster(self);
        }
        self.sync_attention_and_notifications();
        if self.subagent_inspector.open {
            crate::subagent_inspector::refresh_inspector_list(self);
        }
    }

    pub(crate) fn run_command(&mut self, cmd: &str, tx: &mut Tx) {
        if self.active_modal == ActiveModal::Palette {
            self.close_active_modal();
        } else {
            self.palette.close();
        }
        if cmd != "inspect-subagents"
            && (self.active_modal == ActiveModal::SubagentInspector || self.subagent_inspector.open)
        {
            self.subagent_inspector.close();
            if std::mem::take(&mut self.subagent_inspector_wake_armed) {
                tx.cancel_wake(rune::WakeKey::new(8));
            }
            if self.active_modal == ActiveModal::SubagentInspector {
                self.active_modal = ActiveModal::None;
            }
        }
        if let Some(num) = cmd.strip_prefix("project-")
            && let Ok(n) = num.parse::<usize>()
            && (1..=9).contains(&n)
        {
            self.select_project_index(n - 1);
            self.focus_terminal_if_visible(tx);
            return;
        }
        match cmd {
            "open-settings" => self.toggle_settings_modal(),
            "attention" => {
                if self.active_modal == ActiveModal::Attention {
                    self.close_active_modal();
                } else {
                    self.set_active_modal(ActiveModal::Attention);
                }
            }
            "fullscreen" => {
                self.toggle_terminal_fullscreen();
                if self.terminal_fullscreen {
                    self.focus_terminal_if_visible(tx);
                }
            }
            "toggle-explorer" => {
                self.set_terminal_fullscreen(false);
                self.show_explorer = !self.show_explorer;
                if !self.show_explorer {
                    self.explorer_filter.focused = false;
                    self.new_entry_input.focused = false;
                    self.rename_input.focused = false;
                }
                self.save_layout_prefs();
            }
            "toggle-terminal" => {
                self.terminals.end_selection_drag();
                self.set_terminal_fullscreen(false);
                self.show_terminal = !self.show_terminal;
                if !self.show_terminal && !self.has_right_pane_open() {
                    self.set_right_pane(RightPane::Editor);
                }
                if self.show_terminal {
                    self.active_pane = ActivePane::Terminal;
                    self.focus_terminal_if_visible(tx);
                } else {
                    self.active_pane = if self.right_pane == RightPane::Preview {
                        ActivePane::Preview
                    } else {
                        ActivePane::Editor
                    };
                }
                self.save_layout_prefs();
            }
            "toggle-editor" => {
                let was_fullscreen = self.terminal_fullscreen;
                self.set_terminal_fullscreen(false);
                if was_fullscreen || self.right_pane != RightPane::Editor {
                    self.set_right_pane(RightPane::Editor);
                    self.active_pane = ActivePane::Editor;
                } else {
                    self.close_right_pane_completely();
                    self.focus_terminal_if_visible(tx);
                }
                self.save_layout_prefs();
            }
            "save" => self.save_active_file(),
            "save-all" => self.save_all_files(),
            "close-window" => self.request_close_window(tx),
            "rename" => {
                if let Some(rel) = self.explorer_kbd.selected_rel.clone() {
                    let is_dir = self
                        .cached_tree
                        .iter()
                        .find(|n| n.rel_path == rel)
                        .is_some_and(|n| n.is_dir);
                    self.start_rename_entry(&rel, is_dir, tx);
                } else if let Some(tab) = self.editor.active_tab()
                    && !tab.read_only
                    && !std::path::Path::new(&tab.rel_path).is_absolute()
                {
                    let rel = tab.rel_path.clone();
                    self.start_rename_entry(&rel, false, tx);
                }
            }
            "delete" => {
                if let Some(rel) = self.explorer_kbd.selected_rel.clone() {
                    let is_dir = self
                        .cached_tree
                        .iter()
                        .find(|n| n.rel_path == rel)
                        .is_some_and(|n| n.is_dir);
                    self.request_delete_entry(&rel, is_dir, tx);
                }
            }
            "new-file" => self.start_new_entry_in(NewEntryKind::File, None, tx),
            "new-folder" => self.start_new_entry_in(NewEntryKind::Folder, None, tx),
            "next-project" => {
                self.cycle_project(1);
                self.focus_terminal_if_visible(tx);
            }
            "previous-project" => {
                self.cycle_project(-1);
                self.focus_terminal_if_visible(tx);
            }
            "quick-open" => self.open_palette(PaletteMode::QuickOpen, tx),
            "content-search" => self.open_palette(PaletteMode::ContentSearch, tx),
            "session-search" => self.open_palette(PaletteMode::Sessions, tx),
            "command-palette" => self.open_palette(PaletteMode::All, tx),
            "import-github" => {
                self.open_github_modal(None, tx);
            }
            "open-folder" => {
                tx.open_folder(
                    rune::FileDialogOptions {
                        title: "Open project folder".into(),
                        ..Default::default()
                    },
                    |state: &mut AppState, result, tx| {
                        if let Ok(Some(path)) = result
                            && state.open_project_dir(&path).is_ok()
                        {
                            crate::terminal_chooser::sync_terminals_for_active_project(state);
                            state.focus_terminal_if_visible(tx);
                        }
                    },
                );
            }
            "refresh" => self.refresh_tree(),
            "new-terminal" => {
                let mode = if self.active_pane == ActivePane::Shell
                    && self.right_pane == RightPane::Shell
                    && !self.terminal_fullscreen
                {
                    crate::terminal_chooser::ChooserMode::Shells
                } else {
                    crate::terminal_chooser::ChooserMode::Agents
                };
                self.open_terminal_chooser(mode, tx);
            }
            "inspect-subagents" => {
                self.open_subagent_inspector(tx);
            }
            "terminal.new_agent" => {
                if self.active_modal == ActiveModal::TerminalChooser {
                    self.close_active_modal();
                } else {
                    self.terminal_chooser.close();
                }
                self.spawn_core_agent();
                self.reveal_and_focus_agent_pane(tx);
            }
            "close-terminal" => {
                if let Some(idx) = self.terminals.active {
                    self.close_terminal_tab_by_index(idx);
                    self.focus_terminal_if_visible(tx);
                }
            }
            "rename-session" => {
                if let Some(idx) = self.terminals.active {
                    self.begin_terminal_tab_rename(idx, tx);
                }
            }
            "next-terminal" => {
                self.terminals.next_tab();
                self.focus_terminal_if_visible(tx);
            }
            "previous-terminal" => {
                self.terminals.prev_tab();
                self.focus_terminal_if_visible(tx);
            }
            "abort-terminal" => {
                if self.active_pane == ActivePane::Shell
                    && self.right_pane == RightPane::Shell
                    && !self.terminal_fullscreen
                {
                    self.shells.send_interrupt();
                } else {
                    self.terminals.send_interrupt();
                    crate::sync_external_inbox_wake(self, tx);
                }
            }
            "toggle-thinking" => {
                self.update_prefs(|p| p.show_thinking = !p.show_thinking);
                self.terminals
                    .send_thinking_toggle(self.prefs.show_thinking);
            }
            "terminal-find" => {
                self.show_terminal = true;
                if self.terminals.toggle_find() {
                    tx.focus("terminal-find-input", false);
                } else {
                    tx.focus("terminal-viewport", false);
                }
            }
            "layout-terminal-left" => self.set_terminal_layout(TerminalLayout::Left),
            "layout-terminal-right" => self.set_terminal_layout(TerminalLayout::Right),
            "layout-terminal-top" => self.set_terminal_layout(TerminalLayout::Top),
            "layout-terminal-bottom" => self.set_terminal_layout(TerminalLayout::Bottom),
            "open-web-preview" => {
                self.set_terminal_fullscreen(false);
                self.set_right_pane(RightPane::Preview);
                self.active_pane = ActivePane::Preview;
                if self.previews.active_session().is_none()
                    && self.preview_url_input.text.trim().is_empty()
                {
                    self.preview_url_input.replace_text("http://localhost:3000");
                }
            }
            "open-review" => {
                if self.right_pane == RightPane::Review {
                    self.close_review_pane();
                } else {
                    self.open_review_for_active_terminal();
                }
            }
            "timeline-replay" => self.toggle_timeline_replay(),
            "open-checks" => self.open_checks_panel(),
            "run-verify" => self.run_verify_for_active_terminal(),
            "open-worldlines" => self.open_worldlines_panel(),
            "fork-worldline" => self.fork_worldline_for_active_project(),
            "open-plan-board" => self.open_plan_board_panel(),
            "toggle-agent-collaboration" => self.toggle_collab_paused_for_active_project(),
            "open-schedules" => self.open_schedules_panel(),
            "install-cli" => self.install_cli_command(),
            "prune-sessions" => self.prune_old_sessions_command(),
            "check-updates" => self.check_for_updates_command(),
            "copy" | "cut" | "paste" | "select-all" | "undo" | "redo" | "find" => {
                self.dispatch_edit_command(cmd, tx);
            }
            "zoom-in" | "zoom-out" | "zoom-reset" => {
                if self.active_pane == ActivePane::Preview
                    && self.right_pane == RightPane::Preview
                    && !self.terminal_fullscreen
                    && let Some(id) = self.active_preview_id()
                {
                    match cmd {
                        "zoom-in" => self.previews.adjust_zoom(&id, 10),
                        "zoom-out" => self.previews.adjust_zoom(&id, -10),
                        _ => self.previews.reset_zoom(&id),
                    }
                    return;
                }
                let term_focused =
                    matches!(self.active_pane, ActivePane::Terminal | ActivePane::Shell)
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
            _ => {}
        }
    }

    pub(crate) fn active_preview_id(&self) -> Option<String> {
        self.previews
            .active_session()
            .map(|p| p.state.preview_id.clone())
    }

    pub(crate) fn sessions_root_for_active_project(&self) -> std::path::PathBuf {
        resolve_sessions_root_for_project(self.workspace.data_dir(), &self.active_project_key())
    }

    pub(crate) fn open_palette(&mut self, mode: PaletteMode, tx: &mut Tx) {
        self.set_active_modal(ActiveModal::Palette);
        let root = self.active_root();
        let projects = self
            .workspace
            .projects()
            .iter()
            .map(|p| (p.name.clone(), p.root.to_string_lossy().to_string()))
            .collect();
        self.palette
            .set_sessions_root(Some(self.sessions_root_for_active_project()));
        let wake = self.bg_wake.clone();
        self.palette
            .open_with_waker(mode, root.as_deref(), projects, wake);
        tx.focus("palette-query", false);
    }

    pub(crate) fn close_palette(&mut self) {
        if self.active_modal == ActiveModal::Palette {
            self.close_active_modal();
        } else {
            self.palette.close();
        }
    }

    pub(crate) fn activate_palette_item(&mut self, item: PaletteItem, tx: &mut Tx) {
        match item {
            PaletteItem::Github(gh) => {
                self.open_github_modal(Some(&gh.raw_ref), tx);
            }
            PaletteItem::File(m) => {
                self.active_pane = ActivePane::Editor;
                self.close_palette();
                self.open_file(&m.rel_path, false);
            }
            PaletteItem::Command(def) => {
                self.run_command(def.command, tx);
            }
            PaletteItem::Project { index, .. } => {
                self.close_palette();
                self.select_project_index(index);
                self.focus_terminal_if_visible(tx);
            }
            PaletteItem::Content(hit) => {
                self.open_content_search_hit(hit.rel_path, hit.line, hit.col, tx);
            }
            PaletteItem::Session(hit) => {
                self.open_session_hit(hit);
            }
        }
    }

    pub(crate) fn open_session_hit(&mut self, hit: SessionHit) {
        self.close_palette();
        let session_file = resolve_session_resume_file(&hit.session_dir);
        if self.bg_wake.is_some() {
            self.spawn_core_agent_with_resume(None, Some(hit.session_id), Some(session_file), true);
        } else {
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
        }
    }

    pub(crate) fn open_content_search_hit(
        &mut self,
        rel: String,
        line: usize,
        col: usize,
        tx: &mut Tx,
    ) {
        self.active_pane = ActivePane::Editor;
        let query = self.palette.query.text.trim().to_string();
        if !query.is_empty() {
            let hits = self.palette.content_matches.clone();
            let truncated = self.palette.content_truncated;
            self.explorer_content
                .show(query, true, hits, truncated, None);
            if truncated && let Some(root) = self.active_root() {
                let wake = self.bg_wake.clone();
                self.explorer_content.rerun_with_waker(&root, wake);
            }
            self.show_explorer = true;
        }
        self.close_palette();
        self.open_file(&rel, false);
        self.editor.goto_line_col(line, col);
        self.editor.scroll_active_caret_into_view(tx);
    }

    pub(crate) fn close_editor_tab(&mut self, idx: usize) {
        self.request_close_editor_tab(idx);
    }

    pub(crate) fn close_other_editor_tabs(&mut self, keep_idx: usize) {
        self.request_close_other_editor_tabs(keep_idx);
    }

    pub(crate) fn send_preview_edit_action(&mut self, action: PreviewEditAction) {
        if self.guard_preview_busy() {
            return;
        }
        if let Some(id) = self.active_preview_id()
            && let Err(err) = self.previews.edit_action(&id, action)
        {
            self.push_toast(crate::notifications::ToastTone::Error, err);
        }
    }

    fn focused_secret_input_mut(&mut self) -> Option<&mut rune::SecretInput> {
        use crate::settings::SettingsTab;
        use crate::settings_mcp_ops::McpSubTab;

        if self.active_modal != ActiveModal::Settings || self.settings_tab != SettingsTab::Mcp {
            return None;
        }
        if self.mcp_ui.sub_tab == McpSubTab::Installed
            && self.mcp_ui.editing_token_for.is_some()
            && self.mcp_ui.token_input.is_focused()
        {
            return Some(&mut self.mcp_ui.token_input);
        }
        if self.mcp_ui.sub_tab == McpSubTab::Custom
            && !self.mcp_ui.custom_stdio
            && self.mcp_ui.custom_token_input.is_focused()
        {
            return Some(&mut self.mcp_ui.custom_token_input);
        }
        None
    }

    fn focused_text_edit_mut(&mut self) -> Option<(&mut TextEdit, bool, bool)> {
        use crate::settings::SettingsTab;
        use crate::settings_mcp_ops::McpSubTab;
        let explorer_open = self.show_explorer && !self.terminal_fullscreen;
        let right_open = !self.terminal_fullscreen;
        let settings_open = self.active_modal == ActiveModal::Settings;
        let github_open = self.active_modal == ActiveModal::Github;
        let commit_open = self.active_modal == ActiveModal::Commit;
        let terminal_open = self.show_terminal || self.terminal_fullscreen;
        let shell_open = right_open && self.right_pane == RightPane::Shell;
        let preview_open = right_open && self.right_pane == RightPane::Preview;

        if right_open
            && self.right_pane == RightPane::Editor
            && self.editor.find_open
            && self.editor.find_input.focused
        {
            return Some((&mut self.editor.find_input, false, false));
        }
        let settings_tab = self.settings_tab;
        let mcp_sub = self.mcp_ui.sub_tab;
        let mcp_stdio = self.mcp_ui.custom_stdio;
        let modal_inputs: [(bool, &mut TextEdit); 30] = [
            (self.palette.open, &mut self.palette.query),
            (explorer_open, &mut self.explorer_filter),
            (
                explorer_open && self.new_entry_kind.is_some(),
                &mut self.new_entry_input,
            ),
            (
                explorer_open && self.rename_target.is_some(),
                &mut self.rename_input,
            ),
            (preview_open, &mut self.preview_url_input),
            (preview_open, &mut self.preview_note_input),
            (
                preview_open && self.preview_errors_open,
                &mut self.preview_errors_note_input,
            ),
            (
                preview_open && self.preview_errors_open,
                &mut self.preview_drawer_filter,
            ),
            (
                terminal_open && self.terminals.find.open,
                &mut self.terminals.find.query,
            ),
            (
                terminal_open && self.terminals.tab_rename.is_open(),
                &mut self.terminals.tab_rename.edit,
            ),
            (
                shell_open && self.shells.find.open,
                &mut self.shells.find.query,
            ),
            (
                shell_open && self.shells.tab_rename.is_open(),
                &mut self.shells.tab_rename.edit,
            ),
            (github_open, &mut self.github_modal.ref_input),
            (github_open, &mut self.github_modal.note_input),
            (commit_open, &mut self.commit_modal.subject_input),
            (commit_open, &mut self.commit_modal.body_input),
            (settings_open, &mut self.settings_search),
            (
                settings_open && settings_tab == SettingsTab::AgentAlerts,
                &mut self.perm_rule_input,
            ),
            (
                settings_open
                    && settings_tab == SettingsTab::AgentAlerts
                    && self.agent_models_ui.expanded_picker.is_some(),
                &mut self.agent_models_ui.search_input,
            ),
            (
                settings_open && settings_tab == SettingsTab::Mcp && mcp_sub == McpSubTab::Catalog,
                &mut self.mcp_ui.catalog_search,
            ),
            (
                settings_open
                    && settings_tab == SettingsTab::Mcp
                    && mcp_sub == McpSubTab::Installed,
                &mut self.mcp_ui.installed_search,
            ),
            (
                settings_open && settings_tab == SettingsTab::Mcp && mcp_sub == McpSubTab::Custom,
                &mut self.mcp_ui.name_input,
            ),
            (
                settings_open && settings_tab == SettingsTab::Mcp && mcp_sub == McpSubTab::Custom,
                &mut self.mcp_ui.target_input,
            ),
            (
                settings_open
                    && settings_tab == SettingsTab::Mcp
                    && mcp_sub == McpSubTab::Custom
                    && mcp_stdio,
                &mut self.mcp_ui.custom_args_input,
            ),
            (
                settings_open && settings_tab == SettingsTab::Remote,
                &mut self.mcp_ui.companion.port_input,
            ),
            (
                right_open && self.right_pane == RightPane::Checks,
                &mut self.checks_ui.custom_command,
            ),
            (
                right_open && self.right_pane == RightPane::PlanBoard,
                &mut self.plan_board_ui.new_task_input,
            ),
            (
                right_open && self.right_pane == RightPane::PlanBoard,
                &mut self.plan_board_ui.new_note_topic_input,
            ),
            (
                right_open && self.right_pane == RightPane::PlanBoard,
                &mut self.plan_board_ui.new_note_input,
            ),
            (
                right_open && self.right_pane == RightPane::Worldlines,
                &mut self.worldlines_ui.challenge_input,
            ),
        ];
        for (visible, edit) in modal_inputs {
            if visible && edit.focused {
                return Some((edit, false, false));
            }
        }
        if right_open && self.right_pane == RightPane::Schedules && self.schedules_ui.form_open {
            let schedule_inputs = [
                &mut self.schedules_ui.title_input,
                &mut self.schedules_ui.prompt_input,
                &mut self.schedules_ui.date_input,
                &mut self.schedules_ui.time_input,
                &mut self.schedules_ui.interval_input,
                &mut self.schedules_ui.model_input,
            ];
            for edit in schedule_inputs {
                if edit.focused {
                    return Some((edit, false, false));
                }
            }
        }
        if right_open && self.right_pane == RightPane::Editor {
            let read_only = self.editor.active_tab().is_some_and(|t| t.read_only);
            if let Some(edit) = self.editor.active_text_edit_any_mut()
                && edit.focused
            {
                return Some((edit, true, read_only));
            }
        }
        None
    }

    fn apply_text_edit_action(edit: &mut TextEdit, cmd: &str, tx: &mut Tx) -> bool {
        if edit.is_secure() && matches!(cmd, "copy" | "cut" | "undo" | "redo") {
            return false;
        }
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
        let edit = if matches!(cmd, "copy" | "select-all") {
            self.editor.active_text_edit_any_mut()
        } else {
            self.editor.active_text_edit_mut()
        };
        let Some(edit) = edit else {
            return;
        };
        if Self::apply_text_edit_action(edit, cmd, tx) {
            self.on_after_editor_edit();
        }
    }

    /// Synchronizes `active_pane` with whichever pane currently holds text/code focus
    /// (e.g. clicking directly inside `CodeEditor` focuses its `TextEdit` without
    /// firing tab-bar callbacks).
    pub(crate) fn sync_active_pane_from_focus(&mut self) {
        if self.terminal_fullscreen || self.active_modal != ActiveModal::None || self.palette.open {
            return;
        }
        if self.show_terminal
            && ((self.terminals.find.open && self.terminals.find.query.focused)
                || (self.terminals.tab_rename.is_open() && self.terminals.tab_rename.edit.focused))
        {
            self.active_pane = ActivePane::Terminal;
            return;
        }
        match self.right_pane {
            RightPane::Editor => {
                if self
                    .editor
                    .active_text_edit_any_mut()
                    .is_some_and(|e| e.focused)
                    || (self.editor.find_open && self.editor.find_input.focused)
                {
                    self.active_pane = ActivePane::Editor;
                }
            }
            RightPane::Shell => {
                if (self.shells.find.open && self.shells.find.query.focused)
                    || (self.shells.tab_rename.is_open() && self.shells.tab_rename.edit.focused)
                {
                    self.active_pane = ActivePane::Shell;
                }
            }
            RightPane::Preview => {
                if self.preview_url_input.focused
                    || self.preview_note_input.focused
                    || (self.preview_errors_open && self.preview_errors_note_input.focused)
                    || (self.preview_errors_open && self.preview_drawer_filter.focused)
                {
                    self.active_pane = ActivePane::Preview;
                }
            }
            RightPane::Checks => {
                if self.checks_ui.custom_command.focused {
                    self.active_pane = ActivePane::Editor;
                }
            }
            RightPane::PlanBoard => {
                if self.plan_board_ui.new_task_input.focused
                    || self.plan_board_ui.new_note_topic_input.focused
                    || self.plan_board_ui.new_note_input.focused
                {
                    self.active_pane = ActivePane::Editor;
                }
            }
            RightPane::Schedules => {
                if self.schedules_ui.has_focused_input(true) {
                    self.active_pane = ActivePane::Editor;
                }
            }
            RightPane::Worldlines => {
                if self.worldlines_ui.challenge_input.focused {
                    self.active_pane = ActivePane::Editor;
                }
            }
            RightPane::None | RightPane::Review => {}
        }
    }

    pub(crate) fn dispatch_edit_command(&mut self, cmd: &str, tx: &mut Tx) {
        self.sync_active_pane_from_focus();

        if cmd == "find" {
            if self.active_modal == ActiveModal::Settings {
                tx.focus("settings-nav-search", false);
                return;
            }
            if self.active_modal != ActiveModal::None || self.palette.open {
                return;
            }
            let explorer_open = self.show_explorer && !self.terminal_fullscreen;
            let explorer_input_focused = explorer_open
                && (self.explorer_filter.focused
                    || (self.new_entry_kind.is_some() && self.new_entry_input.focused)
                    || (self.rename_target.is_some() && self.rename_input.focused));
            if explorer_input_focused {
                return;
            }
            let editor_searchable = self.editor.active_tab().is_some_and(|t| {
                matches!(
                    t.content,
                    EditorContent::Code {
                        show_diff: false,
                        ..
                    }
                )
            });
            if !self.terminal_fullscreen {
                let editor_focused = self.right_pane == RightPane::Editor
                    && (self
                        .editor
                        .active_text_edit_any_mut()
                        .is_some_and(|e| e.focused)
                        || (self.editor.find_open && self.editor.find_input.focused));
                if (editor_focused || self.active_pane == ActivePane::Editor)
                    && self.right_pane == RightPane::Editor
                {
                    self.active_pane = ActivePane::Editor;
                    if editor_searchable {
                        self.editor.open_find();
                        tx.focus("editor-find-input", false);
                    }
                    return;
                }
                if self.active_pane == ActivePane::Shell && self.right_pane == RightPane::Shell {
                    self.shells.open_find();
                    tx.focus("shell-terminal-find-input", false);
                    return;
                }
                // Any other active right-hand pane (Preview, Review, Checks, Worldlines,
                // PlanBoard, Schedules) must NOT steal focus to the Agents panel on Cmd+F.
                if self.active_pane != ActivePane::Terminal && self.right_pane != RightPane::None {
                    return;
                }
            }
            if self.show_terminal || self.terminal_fullscreen {
                self.show_terminal = true;
                self.terminals.open_find();
                tx.focus("terminal-find-input", false);
            } else if self.right_pane == RightPane::Editor && editor_searchable {
                self.active_pane = ActivePane::Editor;
                self.editor.open_find();
                tx.focus("editor-find-input", false);
            } else if self.right_pane == RightPane::Shell {
                self.active_pane = ActivePane::Shell;
                self.shells.open_find();
                tx.focus("shell-terminal-find-input", false);
            }
            return;
        }

        if let Some(sec) = self.focused_secret_input_mut() {
            match cmd {
                "paste" => {
                    tx.read_clipboard(|s: &mut AppState, content, _| {
                        let txt = content.text();
                        if !txt.is_empty()
                            && let Some(sec) = s.focused_secret_input_mut()
                        {
                            sec.paste(txt);
                        }
                    });
                }
                "select-all" => {
                    let len = sec.len();
                    sec.set_selection(0, len);
                }
                _ => {}
            }
            return;
        }

        if let Some((edit, is_code, read_only)) = self.focused_text_edit_mut() {
            if read_only && !matches!(cmd, "copy" | "select-all") {
                return;
            }
            if cmd == "paste" {
                tx.read_clipboard(move |s: &mut AppState, content, _| {
                    let txt = content.text();
                    if !txt.is_empty()
                        && let Some((ed, code, ro)) = s.focused_text_edit_mut()
                        && !ro
                    {
                        ed.insert(txt);
                        if code {
                            s.on_after_editor_edit();
                        } else if s.editor.find_input.focused {
                            s.editor.refresh_find_matches();
                        } else if s.terminals.find.query.focused {
                            s.terminals.refresh_find();
                        } else if s.shells.find.query.focused {
                            s.shells.refresh_find();
                        } else if s.palette.query.focused {
                            let root = s.active_root();
                            let wake = s.bg_wake.clone();
                            s.palette.refresh_results_with_waker(root.as_deref(), wake);
                        } else if s.explorer_filter.focused {
                            s.refresh_tree();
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
            } else if mutated && self.terminals.find.query.focused {
                self.terminals.refresh_find();
            } else if mutated && self.shells.find.query.focused {
                self.shells.refresh_find();
            } else if mutated && self.palette.query.focused {
                let root = self.active_root();
                let wake = self.bg_wake.clone();
                self.palette
                    .refresh_results_with_waker(root.as_deref(), wake);
            } else if mutated && self.explorer_filter.focused {
                self.refresh_tree();
            }
            return;
        }

        if self.active_modal != ActiveModal::None
            || self.palette.open
            || self.terminal_chooser.open
            || self.subagent_inspector.open
        {
            return;
        }

        match self.active_pane {
            ActivePane::Preview
                if self.right_pane == RightPane::Preview && !self.terminal_fullscreen =>
            {
                let action = match cmd {
                    "copy" => Some(PreviewEditAction::Copy),
                    "cut" => Some(PreviewEditAction::Cut),
                    "paste" => Some(PreviewEditAction::Paste),
                    "select-all" => Some(PreviewEditAction::SelectAll),
                    "undo" => Some(PreviewEditAction::Undo),
                    "redo" => Some(PreviewEditAction::Redo),
                    _ => None,
                };
                if let Some(action) = action {
                    self.send_preview_edit_action(action);
                }
            }
            ActivePane::Editor
                if self.right_pane == RightPane::Editor && !self.terminal_fullscreen =>
            {
                self.apply_code_editor_action(cmd, tx);
            }
            ActivePane::Shell
                if self.right_pane == RightPane::Shell && !self.terminal_fullscreen =>
            {
                match cmd {
                    "copy" => {
                        if let Some(sel) = self.shells.selected_text() {
                            tx.copy(sel);
                        }
                    }
                    "paste" => {
                        tx.read_clipboard(|s: &mut AppState, content, _| {
                            let txt = content.text();
                            if !txt.is_empty() {
                                s.shells.send_paste(txt);
                            }
                        });
                    }
                    "select-all" => self.shells.select_all(),
                    _ => {}
                }
            }
            _ => match cmd {
                "copy" => {
                    if let Some(sel) = self.terminals.selected_text() {
                        tx.copy(sel);
                    } else {
                        self.terminals.request_agent_copy();
                    }
                }
                "paste" => {
                    tx.read_clipboard(|s: &mut AppState, content, tx| {
                        let is_agent = s.terminals.active_tab().is_some_and(|t| {
                            matches!(t.kind, selt_terminal::state::TerminalTabKind::Agent { .. })
                        });
                        if is_agent && let Some(img) = content.image() {
                            crate::terminal_images::stage_clipboard_image(s, img.png());
                            return;
                        }
                        let txt = content.text();
                        if !txt.is_empty() {
                            s.terminals.send_paste(txt);
                            crate::sync_external_inbox_wake(s, tx);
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
            || self.active_modal != ActiveModal::None
        {
            return false;
        }
        let Some(id) = self.active_preview_id() else {
            return false;
        };
        if event.key == Key::Escape {
            let cleared_confirm = self.preview_confirm_clear_site.take().is_some();
            if self
                .previews
                .active_session()
                .is_some_and(|sess| sess.state.inspect)
            {
                self.preview_inspect_drag = None;
                let _ = self.previews.set_inspect(&id, false);
                return true;
            }
            if self
                .previews
                .active_session()
                .is_some_and(|sess| sess.state.loading)
            {
                self.previews.stop_loading(&id);
                return true;
            }
            if cleared_confirm {
                return true;
            }
        }
        let primary = if cfg!(target_os = "macos") {
            event.mods.cmd && !event.mods.ctrl
        } else {
            event.mods.ctrl && !event.mods.logo
        };
        let is_letter = |target: char| {
            event.is_command(target)
                || matches!(&event.key, Key::Text(s) if s.len() == 1 && s.chars().next().is_some_and(|c| c.eq_ignore_ascii_case(&target)))
        };
        if primary {
            if !event.mods.alt {
                let action = if !event.mods.shift && is_letter('c') {
                    Some(PreviewEditAction::Copy)
                } else if !event.mods.shift && is_letter('x') {
                    Some(PreviewEditAction::Cut)
                } else if !event.mods.shift && is_letter('v') {
                    Some(PreviewEditAction::Paste)
                } else if !event.mods.shift && is_letter('a') {
                    Some(PreviewEditAction::SelectAll)
                } else if is_letter('z') {
                    Some(if event.mods.shift {
                        PreviewEditAction::Redo
                    } else {
                        PreviewEditAction::Undo
                    })
                } else {
                    None
                };
                if let Some(action) = action {
                    self.send_preview_edit_action(action);
                    return true;
                }
                if cfg!(target_os = "macos") && event.mods.cmd {
                    let mac_nav = match event.key {
                        Key::Left => Some("ArrowLeft"),
                        Key::Right => Some("ArrowRight"),
                        Key::Up => Some("ArrowUp"),
                        Key::Down => Some("ArrowDown"),
                        Key::Backspace => Some("Backspace"),
                        Key::Delete => Some("Delete"),
                        _ => None,
                    };
                    if let Some(base) = mac_nav {
                        let spec = if event.mods.shift {
                            format!("Meta+Shift+{base}")
                        } else {
                            format!("Meta+{base}")
                        };
                        if let Err(err) = self.previews.key_press(&id, &spec) {
                            self.push_toast(crate::notifications::ToastTone::Error, err);
                        }
                        return true;
                    }
                }
            }
            return false;
        }
        // Do not swallow app/tab switching chords (`Ctrl+Tab`, `Ctrl+1..9`).
        let ctrl_no_meta = if cfg!(target_os = "macos") {
            event.mods.ctrl && !event.mods.cmd
        } else {
            event.mods.ctrl && !event.mods.logo
        };
        if ctrl_no_meta && !event.mods.alt {
            let is_digit = match &event.key {
                Key::Command(c) => ('1'..='9').contains(c),
                Key::Text(s) => s.len() == 1 && matches!(s.as_bytes()[0], b'1'..=b'9'),
                _ => false,
            };
            if event.key == Key::Tab || is_digit {
                return false;
            }
        }

        if let Key::Text(s) = &event.key
            && !event.mods.ctrl
            && !event.mods.cmd
        {
            if s.is_empty() {
                return false;
            }
            return self.send_preview_text(&id, s);
        }

        let Some(spec) = key_event_to_preview_spec(event) else {
            return false;
        };
        if let Err(err) = self.previews.key_press(&id, &spec) {
            self.push_toast(crate::notifications::ToastTone::Error, err);
        }
        true
    }

    pub(crate) fn send_preview_text(&mut self, preview_id: &str, text: &str) -> bool {
        if text.is_empty() {
            return false;
        }
        self.previews.commit_text(preview_id, text);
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
    let is_text = matches!(&event.key, Key::Text(_));
    if event.mods.shift && !is_text {
        parts.push("Shift");
    }
    if event.mods.ctrl {
        parts.push("Ctrl");
    }
    if event.mods.alt && (!is_text || event.mods.ctrl) {
        parts.push("Alt");
    }
    if parts.is_empty() {
        Some(base)
    } else {
        parts.push(&base);
        Some(parts.join("+"))
    }
}

impl AppState {
    pub(crate) fn apply_agent_edited_paths(&mut self) {
        let edited = self.terminals.take_edited_paths();
        if edited.is_empty() {
            return;
        }
        let active_key = self.active_project_key();
        let active_root = self.active_root();
        let mut refreshed_tree = false;

        for (terminal_id, raw_path) in edited {
            if !terminal_id.is_empty() && self.worldlines.is_candidate_terminal(&terminal_id) {
                continue;
            }
            let owner_key = if terminal_id.is_empty() {
                active_key.clone()
            } else if let Some(tab) = self.terminals.tabs.iter().find(|t| t.id == terminal_id) {
                tab.project_key.clone()
            } else {
                continue;
            };
            let owner_root = if owner_key == active_key {
                active_root.clone()
            } else {
                self.workspace
                    .projects()
                    .iter()
                    .find(|p| p.storage_key == owner_key)
                    .map(|p| p.root.clone())
            };
            let Some(root) = owner_root else {
                if raw_path.is_absolute() {
                    let canon_file = std::fs::canonicalize(&raw_path).unwrap_or(raw_path);
                    self.sync_agent_edited_external_file(&owner_key, &active_key, &canon_file);
                }
                continue;
            };
            let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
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
                self.sync_agent_edited_external_file(&owner_key, &active_key, &canon_file);
                continue;
            };
            let rel = rel_os.to_string_lossy().replace('\\', "/");
            if rel.is_empty() || !canon_file.is_file() {
                continue;
            }
            if owner_key == active_key {
                refreshed_tree = true;
                if let Some(tab) = self.editor.tabs.iter().find(|t| t.rel_path == rel) {
                    if !tab.dirty
                        && let Ok(text) = WorkspaceManager::read_text_file(&root, &rel)
                    {
                        self.editor.apply_disk_change(&rel, &text);
                    }
                } else if self.prefs.auto_open_agent_files {
                    self.open_file_with_focus(&rel, true, false);
                }
                self.mark_plan_progress_for_path(&rel);
            } else if let Ok(text) = WorkspaceManager::read_text_file(&root, &rel) {
                let bg_editor = self.project_editors.entry(owner_key.clone()).or_default();
                if let Some(tab) = bg_editor.tabs.iter().find(|t| t.rel_path == rel) {
                    if !tab.dirty {
                        bg_editor.apply_disk_change(&rel, &text);
                    }
                } else if self.prefs.auto_open_agent_files {
                    bg_editor.open_text(&rel, &text, true);
                    self.project_ui.entry(owner_key).or_default().right_pane = RightPane::Editor;
                }
            }
        }
        if refreshed_tree {
            self.refresh_tree();
        }
    }

    fn sync_agent_edited_external_file(
        &mut self,
        owner_key: &str,
        active_key: &str,
        canon_file: &std::path::Path,
    ) {
        if !canon_file.is_file() {
            return;
        }
        let ext_key = canon_file.to_string_lossy().replace('\\', "/");
        if owner_key == active_key {
            if self.editor.tabs.iter().any(|t| t.rel_path == ext_key) {
                if let Ok(text) = std::fs::read_to_string(canon_file) {
                    self.editor.apply_disk_change(&ext_key, &text);
                }
            } else if self.prefs.auto_open_agent_files {
                self.open_external_file(canon_file, true, false);
            }
            return;
        }
        let has_open_tab = self
            .project_editors
            .get(owner_key)
            .is_some_and(|ed| ed.tabs.iter().any(|t| t.rel_path == ext_key));
        if has_open_tab {
            if let Ok(text) = std::fs::read_to_string(canon_file)
                && let Some(bg_editor) = self.project_editors.get_mut(owner_key)
            {
                bg_editor.apply_disk_change(&ext_key, &text);
            }
        } else if self.prefs.auto_open_agent_files
            && matches!(
                selt_editor::kit::classify_media(&ext_key),
                selt_editor::kit::MediaKind::Text
            )
            && let Ok(text) = std::fs::read_to_string(canon_file)
        {
            let bg_editor = self
                .project_editors
                .entry(owner_key.to_string())
                .or_default();
            bg_editor.open_text(&ext_key, &text, true);
            self.project_ui
                .entry(owner_key.to_string())
                .or_default()
                .right_pane = RightPane::Editor;
        }
    }
}
