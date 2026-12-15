//! Application state, lifecycle actions, background polling, and command execution.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use rune::{ColorScheme, Pixels, TextEdit, Tx, Waker};
use selt_editor::kit::{MediaKind, classify_media};
use selt_editor::model::{EditorContent, EditorDiagnostic};
use selt_editor::tabs::EditorState;
use selt_runtime::drafts::DraftStore;
use selt_runtime::external_cli::server::HookServer;
use selt_runtime::github::GithubIntakeResult;
use selt_runtime::leases::LeaseManager;
use selt_runtime::lsp::{LspDiagnosticSeverity, LspManager};
use selt_runtime::preview::WebPreviewManager;
use selt_runtime::roster::TerminalRosterStore;
use selt_runtime::timeline::TimelineReviewStore;
use selt_runtime::verify::VerifyManager;
use selt_runtime::watcher::ProjectWatcher;
use selt_runtime::workspace::{TreeNode, WorkspaceManager, scan_tree, validate_rel_path};
use selt_runtime::worldlines::WorldlineManager;
use selt_shared::preferences::{AppPreferences, default_app_preferences};
use selt_terminal::state::TerminalManager;

use crate::checks_panel::ChecksUiState;
use crate::context_menu::ContextMenuState;
use crate::explorer::NewEntryKind;
use crate::explorer_content::ExplorerContentState;
use crate::explorer_kbd::ExplorerKbdState;
use crate::explorer_ops::{DeleteTarget, ExplorerClipboard, RenameTarget};
use crate::palette::PaletteState;
use crate::plan_board_panel::PlanBoardUiState;
use crate::review_panel::ReviewUiState;
use crate::settings::SettingsTab;
use crate::terminal_chooser::TerminalChooserState;
use crate::timeline_bar::TimelineUiState;
use crate::worldlines_panel::WorldlinesUiState;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ToastNotice {
    pub(crate) terminal_id: String,
    pub(crate) summary: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActivePane {
    #[default]
    Terminal,
    Editor,
    Preview,
}

const MAX_TREE_ENTRIES: usize = 2_000;

fn default_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".selt").join("app")
}

pub(crate) struct AppState {
    pub(crate) prefs: AppPreferences,
    pub(crate) workspace: WorkspaceManager,
    pub(crate) leases: LeaseManager,
    pub(crate) watcher: Option<ProjectWatcher>,
    pub(crate) drafts: DraftStore,
    pub(crate) roster: TerminalRosterStore,
    pub(crate) lsp: LspManager,
    pub(crate) editor: EditorState,
    pub(crate) terminals: TerminalManager,
    pub(crate) timeline: TimelineReviewStore,
    pub(crate) timeline_ui: TimelineUiState,
    pub(crate) review_ui: ReviewUiState,
    pub(crate) verify: VerifyManager,
    pub(crate) checks_ui: ChecksUiState,
    pub(crate) worldlines: WorldlineManager,
    pub(crate) worldlines_ui: WorldlinesUiState,
    pub(crate) plan_board_ui: PlanBoardUiState,
    pub(crate) active_branch: Option<String>,
    pub(crate) cached_tree: Vec<TreeNode>,
    pub(crate) explorer_filter: TextEdit,
    pub(crate) expanded_dirs: HashSet<String>,
    pub(crate) explorer_kbd: ExplorerKbdState,
    pub(crate) explorer_content: ExplorerContentState,
    pub(crate) terminal_drop_hover: bool,
    pub(crate) new_entry_kind: Option<NewEntryKind>,
    pub(crate) new_entry_input: TextEdit,
    pub(crate) explorer_clipboard: Option<ExplorerClipboard>,
    pub(crate) rename_target: Option<RenameTarget>,
    pub(crate) rename_input: TextEdit,
    pub(crate) pending_delete: Option<DeleteTarget>,
    pub(crate) palette: PaletteState,
    pub(crate) previews: WebPreviewManager,
    pub(crate) preview_pixels: HashMap<String, Pixels>,
    pub(crate) preview_synced_gen: HashMap<String, u64>,
    pub(crate) preview_synced_url: Option<(String, String)>,
    pub(crate) preview_url_input: TextEdit,
    pub(crate) preview_note_input: TextEdit,
    pub(crate) preview_errors_note_input: TextEdit,
    pub(crate) preview_errors_open: bool,
    pub(crate) preview_include_errors: bool,
    pub(crate) last_preview_draft: Option<String>,
    pub(crate) show_explorer: bool,
    pub(crate) show_terminal: bool,
    pub(crate) show_editor: bool,
    pub(crate) show_preview: bool,
    pub(crate) terminal_fullscreen: bool,
    pub(crate) explorer_width: f32,
    pub(crate) split_ratio: f32,
    pub(crate) main_panes_span: [f32; 2],
    pub(crate) drag_start_explorer_w: f32,
    pub(crate) drag_start_split_ratio: f32,
    pub(crate) attention_open: bool,
    pub(crate) settings_open: bool,
    pub(crate) settings_tab: SettingsTab,
    pub(crate) toast_notice: Option<ToastNotice>,
    seen_attention_keys: HashSet<String>,
    pub(crate) bg_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) hook_server: Option<HookServer>,
    pub(crate) github_intake_rx: Option<mpsc::Receiver<GithubIntakeResult>>,
    pub(crate) last_github_ref: Option<String>,
    pub(crate) active_pane: ActivePane,
    pub(crate) context_menu: Option<ContextMenuState>,
    pub(crate) terminal_chooser: TerminalChooserState,
    pub(crate) window_span: [f32; 2],
    pub(crate) status_message: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::with_data_dir(default_data_dir())
    }
}

impl AppState {
    pub(crate) fn with_data_dir(data_dir: PathBuf) -> Self {
        let workspace = WorkspaceManager::new(data_dir.clone());
        let prefs = default_app_preferences();
        let events_dir = std::env::var_os("SELT_EVENTS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("events"));
        Self {
            prefs,
            workspace,
            leases: LeaseManager::new(),
            watcher: None,
            drafts: DraftStore::new(data_dir.clone()),
            roster: TerminalRosterStore::new(data_dir.clone()),
            lsp: LspManager::new(None),
            editor: EditorState::default(),
            terminals: TerminalManager::new(Some(events_dir)),
            timeline: TimelineReviewStore::new(),
            timeline_ui: TimelineUiState::default(),
            review_ui: ReviewUiState::default(),
            verify: VerifyManager::new(),
            checks_ui: ChecksUiState::default(),
            worldlines: WorldlineManager::new(data_dir.clone()),
            worldlines_ui: WorldlinesUiState::default(),
            plan_board_ui: PlanBoardUiState::default(),
            active_branch: None,
            cached_tree: Vec::new(),
            explorer_filter: TextEdit::new(""),
            expanded_dirs: HashSet::new(),
            explorer_kbd: ExplorerKbdState::default(),
            explorer_content: ExplorerContentState::default(),
            terminal_drop_hover: false,
            new_entry_kind: None,
            new_entry_input: TextEdit::new(""),
            explorer_clipboard: None,
            rename_target: None,
            rename_input: TextEdit::new(""),
            pending_delete: None,
            palette: PaletteState::default(),
            previews: WebPreviewManager::new(Some(data_dir.join("preview-shots"))),
            preview_pixels: HashMap::new(),
            preview_synced_gen: HashMap::new(),
            preview_synced_url: None,
            preview_url_input: TextEdit::new("http://localhost:3000"),
            preview_note_input: TextEdit::new(""),
            preview_errors_note_input: TextEdit::new(""),
            preview_errors_open: false,
            preview_include_errors: true,
            last_preview_draft: None,
            show_explorer: false,
            show_terminal: true,
            show_editor: false,
            show_preview: false,
            terminal_fullscreen: false,
            explorer_width: 224.0,
            split_ratio: 0.50,
            main_panes_span: [1000.0, 700.0],
            drag_start_explorer_w: 224.0,
            drag_start_split_ratio: 0.50,
            attention_open: false,
            settings_open: false,
            settings_tab: SettingsTab::General,
            toast_notice: None,
            seen_attention_keys: HashSet::new(),
            bg_wake: None,
            hook_server: None,
            github_intake_rx: None,
            last_github_ref: None,
            active_pane: ActivePane::Terminal,
            context_menu: None,
            terminal_chooser: TerminalChooserState::default(),
            window_span: [1440.0, 900.0],
            status_message: None,
        }
    }

    pub(crate) fn from_cli_args() -> Self {
        let mut state = Self::default();
        state.prefs = state.workspace.load_preferences();
        let saved_open = state.prefs.open_projects.clone();
        let saved_active = state.prefs.active_project.clone();
        state.apply_prefs_to_components();

        for root in saved_open {
            let p = PathBuf::from(&root);
            if p.is_dir() {
                let _ = state.open_project_dir(&p);
            }
        }
        if let Some(active) = saved_active
            && let Some(idx) = state
                .workspace
                .projects()
                .iter()
                .position(|p| p.root.to_string_lossy() == active)
        {
            state.workspace.set_active(idx);
            state.refresh_tree();
            state.refresh_active_branch();
        }

        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            if arg == "--project"
                && let Some(dir) = args.next()
            {
                let _ = state.open_project_dir(Path::new(&dir));
            }
        }
        state
    }

    pub(crate) fn attach_waker(&mut self, waker: Waker) {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || waker());
        self.bg_wake = Some(wake.clone());
        self.watcher = ProjectWatcher::new(Some(wake.clone())).ok();
        self.lsp = LspManager::new(Some(wake.clone()));
        self.editor.set_waker(wake.clone());
        self.previews.set_waker(wake.clone());
        self.verify.set_waker(wake.clone());
        self.terminals.set_waker(wake);
        self.apply_prefs_to_components();
        self.sync_watcher_roots();

        let is_headless_scene = std::env::args().any(|a| a == "--snap" || a == "--scene");
        if !is_headless_scene {
            crate::terminal_chooser::init_external_hooks(self, self.bg_wake.clone());
            if self.terminals.tabs.is_empty() {
                crate::terminal_chooser::sync_terminals_for_active_project(self);
            }
        }
    }

    pub(crate) fn apply_prefs_to_components(&mut self) {
        self.editor.word_wrap = self.prefs.word_wrap;
        self.editor.show_minimap = self.prefs.minimap;
        self.editor.font_size = self.prefs.editor_font_size;
        self.editor.font_family = self.prefs.font_family.clone();
        self.terminals.set_font_size(self.prefs.terminal_font_size);
        self.terminals.font_family = self.prefs.font_family.clone();
    }

    pub(crate) fn update_prefs(&mut self, mutate: impl FnOnce(&mut AppPreferences)) {
        mutate(&mut self.prefs);
        self.apply_prefs_to_components();
        let _ = self.workspace.save_preferences(&self.prefs);
    }

    pub(crate) fn reset_preferences(&mut self, tx: &mut Tx) {
        let open_projects = self.prefs.open_projects.clone();
        let active_project = self.prefs.active_project.clone();
        self.prefs = default_app_preferences();
        self.prefs.open_projects = open_projects;
        self.prefs.active_project = active_project;
        self.apply_prefs_to_components();
        let _ = self.workspace.save_preferences(&self.prefs);
        tx.set_color_scheme(ColorScheme::Dark);
        self.status_message = Some("Settings reset to defaults".to_string());
    }

    pub(crate) fn default_terminal_cwd(&self) -> PathBuf {
        self.active_root()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(std::env::temp_dir)
    }

    pub(crate) fn sync_watcher_roots(&mut self) {
        if let Some(watcher) = &mut self.watcher {
            let roots: Vec<PathBuf> = self
                .workspace
                .projects()
                .iter()
                .map(|p| p.root.clone())
                .collect();
            let _ = watcher.sync_roots(&roots);
        }
    }

    pub(crate) fn active_root(&self) -> Option<PathBuf> {
        self.workspace.active_project().map(|p| p.root.clone())
    }

    pub(crate) fn refresh_active_branch(&mut self) {
        self.active_branch = self
            .active_root()
            .and_then(|root| WorkspaceManager::git_branch(&root));
    }

    pub(crate) fn refresh_tree(&mut self) {
        let Some(project) = self.workspace.active_project() else {
            self.cached_tree.clear();
            return;
        };
        self.cached_tree = scan_tree(
            &project.root,
            &self.explorer_filter.text,
            &self.expanded_dirs,
            &project.mine_paths,
            MAX_TREE_ENTRIES,
        );
    }

    pub(crate) fn open_project_dir(&mut self, dir: &Path) -> Result<(), String> {
        let idx = self
            .workspace
            .open_project(dir)
            .map_err(|e| e.to_string())?;
        self.workspace.set_active(idx);
        self.expanded_dirs.clear();
        self.explorer_kbd.reset();
        self.explorer_content.clear();
        self.sync_watcher_roots();
        self.refresh_active_branch();
        self.refresh_tree();
        if let Some(project) = self.workspace.active_project() {
            let key = project.storage_key.clone();
            let drafts = self.drafts.load_drafts(&key);
            self.terminals.set_active_project(key);
            for (rel_path, content) in drafts {
                if validate_rel_path(&rel_path).is_err() {
                    continue;
                }
                self.editor.open_text(&rel_path, &content, false);
                if let Some(tab) = self.editor.tabs.last_mut() {
                    tab.dirty = true;
                }
            }
        }
        let _ = self.workspace.save_preferences(&self.prefs);
        self.status_message = self
            .workspace
            .active_project()
            .map(|p| format!("Opened {}", p.name));
        Ok(())
    }

    pub(crate) fn open_file(&mut self, rel_path: &str, preview: bool) {
        let Some(root) = self.active_root() else {
            return;
        };
        match classify_media(rel_path) {
            MediaKind::Image => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_image(rel_path, bytes);
                    self.show_preview = false;
                    self.show_editor = true;
                }
                Err(err) => self.status_message = Some(format!("Open image failed: {err}")),
            },
            MediaKind::Pdf => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_pdf(rel_path, bytes);
                    self.show_preview = false;
                    self.show_editor = true;
                }
                Err(err) => self.status_message = Some(format!("Open PDF failed: {err}")),
            },
            MediaKind::Text => match WorkspaceManager::read_text_file(&root, rel_path) {
                Ok(text) => {
                    let idx = self.editor.open_text(rel_path, &text, preview);
                    self.show_preview = false;
                    self.show_editor = true;
                    if let Some(tab) = self.editor.tabs.get(idx)
                        && let EditorContent::Code {
                            language, version, ..
                        } = &tab.content
                    {
                        self.lsp
                            .did_open(&root, rel_path, language, *version, &text);
                    }
                }
                Err(err) => self.status_message = Some(format!("Open failed: {err}")),
            },
        }
    }

    pub(crate) fn on_after_editor_edit(&mut self) {
        let Some((rel_path, language, version, text)) = self.editor.sync_dirty_after_edit() else {
            return;
        };
        if let Some(project) = self.workspace.active_project() {
            let root = project.root.clone();
            let storage_key = project.storage_key.clone();
            let _ = self.drafts.save_draft(&storage_key, &rel_path, &text);
            self.lsp
                .did_change(&root, &rel_path, &language, version, &text);
        }
    }

    pub(crate) fn save_active_file(&mut self) {
        let Some(project) = self.workspace.active_project() else {
            return;
        };
        let root = project.root.clone();
        let storage_key = project.storage_key.clone();
        let Some(tab) = self.editor.active_tab() else {
            return;
        };
        let rel_path = tab.rel_path.clone();
        let EditorContent::Code { edit, language, .. } = &tab.content else {
            return;
        };
        let content = edit.text.clone();
        let language = language.clone();

        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let write_res = WorkspaceManager::write_text_file(&root, &rel_path, &content);
        self.leases.release(&lease);

        match write_res {
            Ok(()) => {
                self.editor.mark_saved(&rel_path, &content);
                let _ = self.drafts.clear_draft(&storage_key, &rel_path);
                self.lsp.did_save(&root, &rel_path, &language);
                self.status_message = Some(format!("Saved {rel_path}"));
            }
            Err(err) => {
                self.status_message = Some(format!("Save failed: {err}"));
            }
        }
    }

    pub(crate) fn create_new_entry(&mut self) {
        let Some(kind) = self.new_entry_kind else {
            return;
        };
        let Some(root) = self.active_root() else {
            return;
        };
        let rel_path = self.new_entry_input.text.trim().to_string();
        if rel_path.is_empty() {
            self.new_entry_kind = None;
            return;
        }
        let lease = match self.leases.acquire(&root, "editor") {
            Ok(lease) => lease,
            Err(err) => {
                self.status_message = Some(err.to_string());
                return;
            }
        };
        let res = match kind {
            NewEntryKind::File => WorkspaceManager::create_file(&root, &rel_path),
            NewEntryKind::Folder => WorkspaceManager::create_folder(&root, &rel_path),
        };
        self.leases.release(&lease);

        match res {
            Ok(()) => {
                self.new_entry_kind = None;
                self.new_entry_input = TextEdit::new("");
                self.refresh_tree();
                if kind == NewEntryKind::File {
                    self.open_file(&rel_path, false);
                }
            }
            Err(err) => {
                self.status_message = Some(format!("Create failed: {err}"));
            }
        }
    }

    pub(crate) fn poll_background(&mut self) -> bool {
        let mut changed = false;
        let fs_events = self
            .watcher
            .as_mut()
            .map(ProjectWatcher::drain_events)
            .unwrap_or_default();
        if !fs_events.is_empty() {
            let active = self.active_root();
            let active_run_tid = self.terminals.active_tab().and_then(|t| {
                self.terminals
                    .activity
                    .activity_for(&t.id)
                    .is_some_and(|a| a.run_active)
                    .then(|| t.id.clone())
            });
            for ev in fs_events {
                if active.as_ref() == Some(&ev.project_root) {
                    if let Ok(text) =
                        WorkspaceManager::read_text_file(&ev.project_root, &ev.rel_path)
                    {
                        self.editor.apply_disk_change(&ev.rel_path, &text);
                    }
                    if let Some(tid) = active_run_tid.as_deref() {
                        self.timeline
                            .record_disk_change(tid, &ev.project_root, &ev.rel_path);
                    }
                }
            }
            self.refresh_tree();
            self.refresh_review_hunks();
            self.verify
                .invalidate_all("Workspace files changed after the last verify run.");
            changed = true;
        }

        let lsp_updates = self.lsp.poll();
        if !lsp_updates.is_empty() {
            let active = self.active_root();
            for (root, rel_path) in lsp_updates {
                if active.as_ref() == Some(&root) {
                    let mapped: Vec<EditorDiagnostic> = self
                        .lsp
                        .diagnostics_for(&root, &rel_path)
                        .iter()
                        .map(|d| EditorDiagnostic {
                            line: d.line,
                            col: d.col,
                            is_error: d.severity == LspDiagnosticSeverity::Error,
                            message: d.message.clone(),
                            source: d.source.clone(),
                        })
                        .collect();
                    self.editor.set_diagnostics(&rel_path, mapped);
                    changed = true;
                }
            }
        }
        if self.previews.poll() {
            changed = true;
        }
        if self.sync_preview_pixels() {
            changed = true;
        }
        if crate::terminal_chooser::poll_external_hooks(self) {
            self.sync_attention_notifications();
            changed = true;
        }
        if self.terminals.poll() {
            let active_root = self.active_root();
            let mut mutated = false;
            for ev in self.terminals.take_sidecar_events() {
                if matches!(
                    ev.kind,
                    selt_runtime::sidecar::SidecarEventKind::ToolEnd {
                        ref name,
                        ok: true,
                        ..
                    } if matches!(
                        name.as_str(),
                        "edit" | "edit_file" | "write_file" | "delete_file" | "rename_file"
                    )
                ) {
                    mutated = true;
                }
                self.timeline
                    .record_sidecar_event(active_root.as_deref(), &ev);
            }
            if mutated {
                self.verify
                    .invalidate_all("Agent edited files after the last verify run.");
            }
            self.apply_agent_edited_paths();
            self.refresh_review_hunks();
            self.sync_attention_notifications();
            changed = true;
        }
        if self.verify.poll() {
            changed = true;
        }
        if self.step_timeline_replay() {
            changed = true;
        }
        if let Some(rx) = &self.github_intake_rx
            && let Ok(res) = rx.try_recv()
        {
            self.github_intake_rx = None;
            if self.bg_wake.is_some() && self.terminals.tabs.is_empty() {
                let cwd = self.default_terminal_cwd();
                let _ = self.terminals.spawn_shell(cwd);
            }
            self.last_preview_draft = Some(res.draft.clone());
            self.terminals.send_paste(&res.draft);
            self.terminal_fullscreen = false;
            self.show_terminal = true;
            self.active_pane = ActivePane::Terminal;
            self.status_message = Some(if res.fetched_metadata {
                format!("Sent GitHub {} to terminal", res.reference_label)
            } else {
                format!("Sent GitHub {} link to terminal", res.reference_label)
            });
            changed = true;
        }
        changed
    }

    pub(crate) fn sync_attention_notifications(&mut self) {
        let items = self.terminals.activity.attention_items();
        let mut live_keys = HashSet::new();
        let mut newest: Option<ToastNotice> = None;
        for item in &items {
            let key = format!("{}::{}", item.terminal_id, item.summary);
            if self.seen_attention_keys.insert(key.clone()) {
                newest = Some(ToastNotice {
                    terminal_id: item.terminal_id.clone(),
                    summary: item.summary.clone(),
                });
            }
            live_keys.insert(key);
        }
        self.seen_attention_keys.retain(|k| live_keys.contains(k));
        if self.prefs.notify_on_blocked
            && let Some(notice) = newest
        {
            self.toast_notice = Some(notice);
        } else if let Some(cur) = &self.toast_notice {
            let cur_key = format!("{}::{}", cur.terminal_id, cur.summary);
            if !live_keys.contains(&cur_key) {
                self.toast_notice = None;
            }
        }
    }

    pub(crate) fn focus_attention_terminal(&mut self, terminal_id: &str) {
        if let Some(proj_key) = self
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == terminal_id)
            .map(|t| t.project_key.clone())
            && let Some(idx) = self
                .workspace
                .projects()
                .iter()
                .position(|p| p.storage_key == proj_key)
        {
            self.workspace.set_active(idx);
            self.expanded_dirs.clear();
            self.refresh_active_branch();
            self.refresh_tree();
            self.terminals.set_active_project(proj_key);
        }
        self.terminals.activate_by_id(terminal_id);
        self.terminal_fullscreen = false;
        self.show_terminal = true;
        self.active_pane = ActivePane::Terminal;
        self.attention_open = false;
        self.toast_notice = None;
    }

    pub(crate) fn active_project_key(&self) -> String {
        self.workspace
            .active_project()
            .map(|p| p.storage_key.clone())
            .unwrap_or_else(|| "standalone".to_string())
    }

    pub(crate) fn sync_preview_pixels(&mut self) -> bool {
        let mut changed = false;
        let active_id = self
            .previews
            .active_session()
            .map(|s| (s.state.preview_id.clone(), s.state.url.clone()));

        for session in self.previews.sessions() {
            let id = &session.state.preview_id;
            if let Some(frame) = &session.frame
                && self.preview_synced_gen.get(id).copied() != Some(frame.generation)
            {
                let pixels = self.preview_pixels.entry(id.clone()).or_default();
                pixels.set(frame.width, frame.height, frame.rgba.clone());
                self.preview_synced_gen.insert(id.clone(), frame.generation);
                changed = true;
            }
        }
        self.preview_pixels
            .retain(|id, _| self.previews.session_by_id(id).is_some());
        self.preview_synced_gen
            .retain(|id, _| self.previews.session_by_id(id).is_some());

        if let Some((id, url)) = active_id {
            if url != "about:blank" {
                let key = (id, url.clone());
                if self.preview_synced_url.as_ref() != Some(&key) {
                    self.preview_url_input.text = url;
                    self.preview_synced_url = Some(key);
                }
            }
        } else {
            self.preview_synced_url = None;
        }
        changed
    }

    pub(crate) fn open_preview_url(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        let active_id = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone());
        let res = if let Some(id) = active_id {
            self.previews.navigate(&id, raw_url)
        } else {
            self.previews.open_preview(&project_id, raw_url).map(|_| ())
        };
        if let Err(err) = res {
            self.status_message = Some(err);
        } else {
            self.show_preview = true;
            let _ = self.sync_preview_pixels();
        }
    }

    pub(crate) fn open_new_preview_tab(&mut self, raw_url: &str) {
        let project_id = self.active_project_key();
        match self.previews.open_preview(&project_id, raw_url) {
            Ok(_) => {
                self.show_preview = true;
                let _ = self.sync_preview_pixels();
            }
            Err(err) => self.status_message = Some(err),
        }
    }

    pub(crate) fn send_preview_selection_to_terminal(&mut self) {
        let Some(id) = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone())
        else {
            return;
        };
        let note = self.preview_note_input.text.clone();
        let Some(draft) =
            self.previews
                .draft_for_selection(&id, Some(&note), self.preview_include_errors)
        else {
            return;
        };
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.preview_note_input = TextEdit::new("");
        self.previews.clear_selection(&id);
        self.status_message = Some("Sent preview selection to terminal".to_string());
    }

    pub(crate) fn send_preview_errors_to_terminal(&mut self) {
        let Some(id) = self
            .previews
            .active_session()
            .map(|s| s.state.preview_id.clone())
        else {
            return;
        };
        let note = self.preview_errors_note_input.text.clone();
        let Some(draft) = self.previews.draft_for_errors(&id, Some(&note)) else {
            return;
        };
        self.terminals.send_paste(&draft);
        self.last_preview_draft = Some(draft);
        self.preview_errors_note_input = TextEdit::new("");
        self.preview_errors_open = false;
        self.status_message = Some("Sent preview errors to terminal".to_string());
    }
}
