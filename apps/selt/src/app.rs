//! Application state, lifecycle actions, background polling, and command execution.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use rune::{ColorScheme, Pixels, TextEdit, Tx, Waker};
use selt_editor::kit::{MediaKind, classify_media};
use selt_editor::model::{EditorContent, EditorDiagnostic};
use selt_editor::tabs::EditorState;
use selt_runtime::app_update::{AppUpdateConfig, AppUpdateManager, AppUpdateState};
use selt_runtime::cli_server::{CliControlResponse, CliControlServer};
use selt_runtime::commit_message::CommitMessageDraft;
use selt_runtime::drafts::DraftStore;
use selt_runtime::external_cli::server::HookServer;
use selt_runtime::github::GithubIntakeResult;
use selt_runtime::leases::LeaseManager;
use selt_runtime::lsp::{LspDiagnosticSeverity, LspManager};
use selt_runtime::preview::WebPreviewManager;
use selt_runtime::roster::TerminalRosterStore;
use selt_runtime::secret_vault::SecretVault;
use selt_runtime::timeline::TimelineReviewStore;
use selt_runtime::verify::VerifyManager;
use selt_runtime::watcher::ProjectWatcher;
use selt_runtime::workspace::{TreeNode, WorkspaceManager, scan_tree, validate_rel_path};
use selt_runtime::workspace_layout::{LayoutState, load_layout_state, save_layout_state};
use selt_runtime::worldlines::WorldlineManager;
use selt_shared::permissions::{PermissionRuleKind, ProjectPermissionRules};
#[cfg(test)]
use selt_shared::preferences::AlertSound;
use selt_shared::preferences::{AppPreferences, SoundEvent, default_app_preferences};
use selt_terminal::state::{TerminalLayout, TerminalManager};

use crate::activity_pane::ActivityUiState;
use crate::bg_ops::{AsyncPreviewRpcTable, AsyncReviewHub, AsyncTreeHub, BgDraftWriter};
use crate::checks_panel::ChecksUiState;
use crate::commit_modal::CommitModalState;
use crate::context_menu::ContextMenuState;
use crate::explorer::NewEntryKind;
use crate::explorer_content::ExplorerContentState;
use crate::explorer_kbd::ExplorerKbdState;
use crate::explorer_ops::{DeleteTarget, ExplorerClipboard, RenameTarget};
use crate::github_modal::GithubModalState;
use crate::notifications::StackedToast;
use crate::palette::PaletteState;
use crate::plan_board_panel::PlanBoardUiState;
use crate::preview_ops::PreviewSelectionExport;
use crate::review_panel::ReviewUiState;
use crate::schedules_panel::SchedulesUiState;
use crate::secret_broker::{PendingSecretClipboardClear, PendingSecretClipboardRead};
use crate::settings::SettingsTab;
use crate::settings_mcp::McpSettingsUiState;
use crate::shortcuts::ShortcutRecorderState;
use crate::subagent_inspector::SubagentInspectorState;
use crate::terminal_chooser::TerminalChooserState;
use crate::timeline_bar::TimelineUiState;
use crate::unsaved::{
    GENERAL_WORKSPACE_KEY, PendingDraftWrite, PendingUnsavedPrompt, ProjectUiState,
    empty_project_editors,
};
use crate::worldlines_panel::WorldlinesUiState;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum PreviewDrawerTab {
    #[default]
    Errors,
    Console,
    Network,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActivePane {
    #[default]
    Terminal,
    Editor,
    Preview,
    Shell,
}

/// Responsive width tier for the active right-hand workbench pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RightPaneTier {
    /// Narrow right pane (< 480px): split view with explorer open or small window.
    Compact,
    /// Mid-width right pane (480px..580px): standard split view.
    Medium,
    /// Wide right pane (>= 580px): expanded pane or large display.
    Wide,
}

impl RightPaneTier {
    pub(crate) fn from_width(width: f32) -> Self {
        if width <= 0.0 {
            // Safe pre-layout default so frame 0 keeps wide behavior.
            Self::Wide
        } else if width < 480.0 {
            Self::Compact
        } else if width < 580.0 {
            Self::Medium
        } else {
            Self::Wide
        }
    }

    pub(crate) fn is_compact(self) -> bool {
        matches!(self, Self::Compact)
    }

    pub(crate) fn is_wide(self) -> bool {
        matches!(self, Self::Wide)
    }
}

/// Mutually exclusive right-hand workbench pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RightPane {
    #[default]
    None,
    Editor,
    Preview,
    Shell,
    Review,
    Checks,
    Worldlines,
    PlanBoard,
    Schedules,
}

/// Mutually exclusive floating modal / popover overlay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ActiveModal {
    #[default]
    None,
    Settings,
    Attention,
    Palette,
    TerminalChooser,
    SubagentInspector,
    Github,
    Commit,
}

const MAX_TREE_ENTRIES: usize = 2_000;

pub(crate) fn default_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".selt").join("app")
}

/// Resolves a usable fallback cwd when no project is active. macOS `.app` bundles launched
/// from Finder/Spotlight/Dock inherit `current_dir() == "/"`, which is read-only and forces
/// General workspace sessions/subagents to prefix every command with `cd`. Prefer `home_dir`
/// whenever `current_dir` is the filesystem root (`parent().is_none()`) or missing.
pub(crate) fn resolve_fallback_terminal_cwd(
    current_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
) -> PathBuf {
    let usable_current = current_dir.filter(|p| p.is_dir() && p.parent().is_some());
    let usable_home = home_dir.filter(|p| p.is_dir());
    usable_current
        .or(usable_home)
        .unwrap_or_else(std::env::temp_dir)
}

pub(crate) type PendingCliHandoffWaiter = (Option<u64>, mpsc::Sender<CliControlResponse>);

pub(crate) struct AppState {
    pub(crate) prefs: AppPreferences,
    pub(crate) workspace: WorkspaceManager,
    pub(crate) leases: LeaseManager,
    pub(crate) watcher: Option<ProjectWatcher>,
    pub(crate) drafts: DraftStore,
    pub(crate) roster: TerminalRosterStore,
    pub(crate) lsp: LspManager,
    pub(crate) editor: EditorState,
    pub(crate) project_editors: HashMap<String, EditorState>,
    pub(crate) project_ui: HashMap<String, ProjectUiState>,
    pub(crate) editor_project_key: String,
    pub(crate) pending_unsaved: Option<PendingUnsavedPrompt>,
    pub(crate) pending_draft_writes: HashMap<String, PendingDraftWrite>,
    pub(crate) terminals: TerminalManager,
    pub(crate) shells: TerminalManager,
    pub(crate) timeline: TimelineReviewStore,
    pub(crate) timeline_ui: TimelineUiState,
    pub(crate) activity_ui: ActivityUiState,
    pub(crate) review_ui: ReviewUiState,
    pub(crate) verify: VerifyManager,
    pub(crate) checks_ui: ChecksUiState,
    pub(crate) worldlines: WorldlineManager,
    pub(crate) worldlines_ui: WorldlinesUiState,
    pub(crate) plan_board_ui: PlanBoardUiState,
    pub(crate) schedules_ui: SchedulesUiState,
    pub(crate) active_branch: Option<String>,
    pub(crate) cached_tree: Vec<TreeNode>,
    pub(crate) bg_tree: AsyncTreeHub,
    pub(crate) bg_review: AsyncReviewHub,
    pub(crate) explorer_scroll_y: f32,
    pub(crate) explorer_viewport_h: f32,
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
    pub(crate) bg_preview_rpc: AsyncPreviewRpcTable,
    pub(crate) preview_selection_export_rx: Option<mpsc::Receiver<PreviewSelectionExport>>,
    pub(crate) preview_pixels: HashMap<String, Pixels>,
    pub(crate) preview_synced_gen: HashMap<String, u64>,
    pub(crate) preview_synced_url: Option<(String, String)>,
    pub(crate) preview_url_input: TextEdit,
    pub(crate) preview_note_input: TextEdit,
    pub(crate) preview_errors_note_input: TextEdit,
    pub(crate) preview_errors_open: bool,
    pub(crate) preview_more_open: bool,
    pub(crate) preview_drawer_tab: PreviewDrawerTab,
    pub(crate) preview_drawer_filter: TextEdit,
    pub(crate) preview_confirm_clear_site: Option<String>,
    pub(crate) preview_wheel_accum: [f32; 2],
    pub(crate) preview_expanded_log: Option<usize>,
    pub(crate) preview_include_errors: bool,
    pub(crate) preview_inspect_drag: Option<(i32, i32, i32, i32)>,
    pub(crate) last_preview_draft: Option<String>,
    pub(crate) show_explorer: bool,
    pub(crate) show_terminal: bool,
    pub(crate) right_pane_expanded_hid_terminal: bool,
    pub(crate) right_pane: RightPane,
    pub(crate) terminal_fullscreen: bool,
    pub(crate) explorer_width: f32,
    pub(crate) split_ratio: f32,
    pub(crate) main_panes_span: [f32; 2],
    pub(crate) right_pane_span: [f32; 2],
    pub(crate) drag_start_explorer_w: f32,
    pub(crate) drag_start_split_ratio: f32,
    pub(crate) active_modal: ActiveModal,
    pub(crate) settings_tab: SettingsTab,
    pub(crate) settings_search: TextEdit,
    pub(crate) cli_installed: bool,
    pub(crate) mcp_ui: McpSettingsUiState,
    pub(crate) project_permissions: ProjectPermissionRules,
    pub(crate) settings_memories: crate::settings_memories::SettingsMemoriesState,
    pub(crate) perm_rule_kind: PermissionRuleKind,
    pub(crate) perm_rule_input: TextEdit,
    pub(crate) github_modal: GithubModalState,
    pub(crate) commit_modal: CommitModalState,
    pub(crate) commit_draft_rx: Option<mpsc::Receiver<CommitMessageDraft>>,
    pub(crate) shortcut_recorder: ShortcutRecorderState,
    pub(crate) prefs_load_error: Option<String>,
    pub(crate) last_saved_layout: Option<LayoutState>,
    pub(crate) window_focused: bool,
    pub(crate) stacked_toasts: Vec<StackedToast>,
    pub(crate) toast_seq: u64,
    pub(crate) toast_wake_armed: bool,
    pub(crate) collab_grace_wake_armed: bool,
    pub(crate) external_inbox_wake_armed: bool,
    pub(crate) subagent_inspector_wake_armed: bool,
    pub(crate) seen_attention_keys: HashSet<String>,
    pub(crate) previously_working_terminals: HashSet<String>,
    pub(crate) os_notify_cooldowns: HashMap<String, Instant>,
    pub(crate) sound_cooldowns: HashMap<SoundEvent, Instant>,
    pub(crate) last_sound_at: Option<Instant>,
    pub(crate) seen_verify_pass_keys: HashSet<String>,
    pub(crate) expanded_sound_event: Option<SoundEvent>,
    pub(crate) agent_models_ui: crate::settings_models::AgentModelsSettingsUi,
    #[cfg(test)]
    pub(crate) dispatched_sounds: Vec<(SoundEvent, AlertSound)>,
    #[cfg(test)]
    pub(crate) previewed_sounds: Vec<AlertSound>,
    #[cfg(test)]
    pub(crate) dispatched_os_notifications: Vec<(String, String, String, Option<String>)>,
    pub(crate) bg_wake: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) bg_draft_writer: Option<BgDraftWriter>,
    pub(crate) hook_server: Option<HookServer>,
    pub(crate) cli_server: Option<CliControlServer>,
    pub(crate) pending_cli_handoffs: HashMap<String, Vec<PendingCliHandoffWaiter>>,
    pub(crate) secret_vault: SecretVault,
    pub(crate) pending_secret_clipboard_reads: Vec<PendingSecretClipboardRead>,
    pub(crate) pending_secret_clipboard_writes: Vec<String>,
    pub(crate) secret_clipboard_clear: Option<PendingSecretClipboardClear>,
    pub(crate) pending_focus_terminal: bool,
    pub(crate) github_intake_rx: Option<mpsc::Receiver<GithubIntakeResult>>,
    pub(crate) last_github_ref: Option<String>,
    pub(crate) active_pane: ActivePane,
    pub(crate) context_menu: Option<ContextMenuState>,
    pub(crate) terminal_chooser: TerminalChooserState,
    pub(crate) subagent_inspector: SubagentInspectorState,
    pub(crate) app_updater: AppUpdateManager,
    pub(crate) app_update_state: AppUpdateState,
    pub(crate) notified_update_ready_version: Option<String>,
    pub(crate) manual_update_check_pending: bool,
    pub(crate) show_update_check_error_pill: bool,
    pub(crate) confirm_clear_browser_data: bool,
    pub(crate) bg_clear_browser_data: Option<mpsc::Receiver<Result<u64, String>>>,
    pub(crate) window_span: [f32; 2],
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
        let mut previews = WebPreviewManager::new(Some(data_dir.join("preview-shots")));
        previews.set_active_project(GENERAL_WORKSPACE_KEY);
        let app_updater = AppUpdateManager::new(AppUpdateConfig::production(
            env!("CARGO_PKG_VERSION"),
            data_dir.clone(),
        ));
        let app_update_state = app_updater.state();
        let plan_board_ui = PlanBoardUiState {
            board_notes_store: Some(selt_runtime::plan_board::BoardNotesStore::new(
                data_dir.clone(),
            )),
            ..Default::default()
        };
        let mut state = Self {
            prefs,
            workspace,
            leases: LeaseManager::new(),
            watcher: None,
            drafts: DraftStore::new(data_dir.clone()),
            roster: TerminalRosterStore::new(data_dir.clone()),
            lsp: LspManager::new(None),
            editor: EditorState::default(),
            project_editors: empty_project_editors(),
            project_ui: HashMap::new(),
            editor_project_key: GENERAL_WORKSPACE_KEY.to_string(),
            pending_unsaved: None,
            pending_draft_writes: HashMap::new(),
            terminals: TerminalManager::new(Some(events_dir)),
            shells: TerminalManager::new(None),
            timeline: TimelineReviewStore::new(),
            timeline_ui: TimelineUiState::default(),
            activity_ui: ActivityUiState::default(),
            review_ui: ReviewUiState::default(),
            verify: VerifyManager::new(),
            checks_ui: ChecksUiState::default(),
            worldlines: WorldlineManager::open_with_recovery(data_dir.clone()),
            worldlines_ui: WorldlinesUiState::default(),
            plan_board_ui,
            schedules_ui: SchedulesUiState::default(),
            active_branch: None,
            cached_tree: Vec::new(),
            bg_tree: AsyncTreeHub::default(),
            bg_review: AsyncReviewHub::default(),
            explorer_scroll_y: 0.0,
            explorer_viewport_h: 600.0,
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
            previews,
            bg_preview_rpc: AsyncPreviewRpcTable::default(),
            preview_selection_export_rx: None,
            preview_pixels: HashMap::new(),
            preview_synced_gen: HashMap::new(),
            preview_synced_url: None,
            preview_url_input: TextEdit::new("http://localhost:3000"),
            preview_note_input: TextEdit::new(""),
            preview_errors_note_input: TextEdit::new(""),
            preview_errors_open: false,
            preview_more_open: false,
            preview_drawer_tab: PreviewDrawerTab::Errors,
            preview_drawer_filter: TextEdit::new(""),
            preview_confirm_clear_site: None,
            preview_wheel_accum: [0.0, 0.0],
            preview_expanded_log: None,
            preview_include_errors: true,
            preview_inspect_drag: None,
            last_preview_draft: None,
            show_explorer: false,
            show_terminal: true,
            right_pane_expanded_hid_terminal: false,
            right_pane: RightPane::None,
            terminal_fullscreen: false,
            explorer_width: 224.0,
            split_ratio: 0.50,
            main_panes_span: [1000.0, 700.0],
            right_pane_span: [0.0, 0.0],
            drag_start_explorer_w: 224.0,
            drag_start_split_ratio: 0.50,
            active_modal: ActiveModal::None,
            settings_tab: SettingsTab::General,
            settings_search: TextEdit::new(""),
            cli_installed: false,
            mcp_ui: McpSettingsUiState::default(),
            project_permissions: ProjectPermissionRules::default(),
            settings_memories: crate::settings_memories::SettingsMemoriesState::default(),
            perm_rule_kind: PermissionRuleKind::Bash,
            perm_rule_input: TextEdit::new(""),
            github_modal: GithubModalState::default(),
            commit_modal: CommitModalState::default(),
            commit_draft_rx: None,
            shortcut_recorder: ShortcutRecorderState::default(),
            prefs_load_error: None,
            last_saved_layout: None,
            window_focused: true,
            stacked_toasts: Vec::new(),
            toast_seq: 0,
            toast_wake_armed: false,
            collab_grace_wake_armed: false,
            external_inbox_wake_armed: false,
            subagent_inspector_wake_armed: false,
            seen_attention_keys: HashSet::new(),
            previously_working_terminals: HashSet::new(),
            os_notify_cooldowns: HashMap::new(),
            sound_cooldowns: HashMap::new(),
            last_sound_at: None,
            seen_verify_pass_keys: HashSet::new(),
            expanded_sound_event: None,
            agent_models_ui: crate::settings_models::AgentModelsSettingsUi::default(),
            #[cfg(test)]
            dispatched_sounds: Vec::new(),
            #[cfg(test)]
            previewed_sounds: Vec::new(),
            #[cfg(test)]
            dispatched_os_notifications: Vec::new(),
            bg_wake: None,
            bg_draft_writer: None,
            hook_server: None,
            cli_server: None,
            pending_cli_handoffs: HashMap::new(),
            secret_vault: SecretVault::new(),
            pending_secret_clipboard_reads: Vec::new(),
            pending_secret_clipboard_writes: Vec::new(),
            secret_clipboard_clear: None,
            pending_focus_terminal: false,
            github_intake_rx: None,
            last_github_ref: None,
            active_pane: ActivePane::Terminal,
            context_menu: None,
            terminal_chooser: TerminalChooserState::default(),
            subagent_inspector: SubagentInspectorState::default(),
            app_updater,
            app_update_state,
            notified_update_ready_version: None,
            manual_update_check_pending: false,
            show_update_check_error_pill: false,
            confirm_clear_browser_data: false,
            bg_clear_browser_data: None,
            window_span: [1440.0, 900.0],
        };
        state.init_scheduled_tasks_store(&data_dir);
        state
    }

    pub(crate) fn right_pane_tier(&self) -> RightPaneTier {
        RightPaneTier::from_width(self.right_pane_span[0])
    }

    pub(crate) fn load_preferences_on_startup(&mut self, emit_toast: bool) {
        match self.workspace.load_preferences_checked() {
            Ok(prefs) => {
                self.prefs = prefs;
                self.prefs_load_error = None;
            }
            Err(err) => {
                self.prefs = default_app_preferences();
                if emit_toast {
                    self.push_toast(
                        crate::notifications::ToastTone::Error,
                        format!("Preferences file could not be loaded (saves paused): {err}"),
                    );
                }
                self.prefs_load_error = Some(err);
            }
        }
    }

    pub(crate) fn from_cli_args() -> Self {
        let mut state = Self::default();
        let is_headless_scene = std::env::args().any(|a| a == "--snap" || a == "--scene");
        state.load_preferences_on_startup(!is_headless_scene);
        let saved_layout = load_layout_state(state.workspace.data_dir());
        state.last_saved_layout = saved_layout.clone();
        if let Some(layout) = &saved_layout {
            state.explorer_width = layout.explorer_width;
            state.split_ratio = layout.split_ratio;
            state.terminals.layout = match layout.terminal_layout.as_str() {
                "right" => TerminalLayout::Right,
                "top" => TerminalLayout::Top,
                "bottom" => TerminalLayout::Bottom,
                _ => TerminalLayout::Left,
            };
        }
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
            state.swap_editor_for_active_project();
            state.refresh_tree();
            state.refresh_active_branch();
        }
        if let Some(layout) = &saved_layout
            && state.workspace.active_project().is_some()
        {
            state.show_explorer = layout.show_explorer;
            if layout.show_editor {
                state.right_pane = RightPane::Editor;
            }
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
        self.bg_draft_writer = Some(BgDraftWriter::spawn(
            self.workspace.data_dir().to_path_buf(),
            wake.clone(),
        ));
        self.watcher = ProjectWatcher::new(Some(wake.clone())).ok();
        self.lsp = LspManager::new(Some(wake.clone()));
        self.editor.set_waker(wake.clone());
        self.previews.set_waker(wake.clone());
        self.verify.set_waker(wake.clone());
        self.app_updater.set_waker(wake.clone());
        self.terminals.set_waker(wake.clone());
        self.shells.set_waker(wake);
        self.apply_prefs_to_components();
        self.sync_watcher_roots();

        let is_headless_scene = std::env::args().any(|a| a == "--snap" || a == "--scene");
        if !is_headless_scene {
            if !cfg!(test)
                && let Some(wake) = self.bg_wake.clone()
            {
                selt_runtime::os_notify::init_os_notifications(wake);
            }
            crate::terminal_chooser::init_external_hooks(self, self.bg_wake.clone());
            self.ensure_cli_server();
            if self.terminals.tabs.is_empty() {
                crate::terminal_chooser::sync_terminals_for_active_project(self);
            }
            if !cfg!(test) && self.prefs.companion_enabled && self.mcp_ui.companion.server.is_none()
            {
                self.refresh_companion_status();
                self.toggle_companion_server();
            }
            if !cfg!(test) {
                self.app_updater.start();
                self.spawn_startup_housekeeping();
            }
        }
    }

    pub(crate) fn apply_prefs_to_components(&mut self) {
        self.editor.word_wrap = self.prefs.word_wrap;
        self.editor.show_minimap = self.prefs.minimap;
        self.editor.font_size = self.prefs.editor_font_size;
        self.editor.font_family = self.prefs.font_family.clone();
        self.terminals
            .set_font_family(self.prefs.font_family.clone());
        self.terminals.set_font_size(self.prefs.terminal_font_size);
        self.terminals.set_theme_id(self.prefs.theme);
        self.shells.set_font_family(self.prefs.font_family.clone());
        self.shells.set_font_size(self.prefs.terminal_font_size);
        self.shells.set_theme_id(self.prefs.theme);
    }

    pub(crate) fn persist_preferences_if_healthy(&mut self) {
        if self.prefs_load_error.is_some() {
            return;
        }
        if let Err(err) = self.workspace.save_preferences(&self.prefs) {
            self.push_toast(
                crate::notifications::ToastTone::Error,
                format!("Failed to save preferences: {err}"),
            );
        }
    }

    fn spawn_startup_housekeeping(&self) {
        let data_dir = self.workspace.data_dir().to_path_buf();
        let preview_cache_dir = data_dir.join("preview-shots").join("cef-profiles");
        let events_dir = std::env::var_os("SELT_EVENTS_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| data_dir.join("events"));
        let mut session_bases = vec![data_dir.join("agent-sessions")];
        if data_dir == default_data_dir()
            && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
        {
            let legacy = PathBuf::from(home).join(".selt").join("agent-sessions");
            if legacy != session_bases[0] {
                session_bases.push(legacy);
            }
        }
        let mut active_sessions = self.roster.all_rostered_session_ids();
        let mut active_terminal_ids = std::collections::BTreeSet::new();
        for t in &self.terminals.tabs {
            active_terminal_ids.insert(t.id.clone());
            if let selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid),
                ..
            } = &t.kind
            {
                active_sessions.insert(sid.clone());
            }
        }
        let _ = std::thread::Builder::new()
            .name("selt-housekeeping".into())
            .spawn(move || {
                selt_runtime::preview::manager::prune_legacy_preview_cache(&preview_cache_dir);
                selt_runtime::preview::manager::prune_stale_code_sign_clones(&preview_cache_dir);
                selt_runtime::sidecar::SidecarTailer::reap_stale_files(
                    &events_dir,
                    std::time::Duration::from_secs(24 * 3600),
                    &active_terminal_ids,
                );
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                let policy = selt_runtime::session_retention::RetentionPolicy::default();
                for sessions_base in session_bases {
                    let Ok(base_meta) = std::fs::symlink_metadata(&sessions_base) else {
                        continue;
                    };
                    if !base_meta.file_type().is_dir() || base_meta.file_type().is_symlink() {
                        continue;
                    }
                    let Ok(entries) = std::fs::read_dir(&sessions_base) else {
                        continue;
                    };
                    for entry in entries.flatten() {
                        let name = entry.file_name();
                        if name.to_string_lossy().starts_with('.') {
                            continue;
                        }
                        if entry
                            .file_type()
                            .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink())
                        {
                            let _ = selt_runtime::session_retention::prune_old_sessions(
                                &entry.path(),
                                &active_sessions,
                                &policy,
                                now_ms,
                            );
                        }
                    }
                }
            });
    }

    pub(crate) fn save_layout_prefs(&mut self) {
        let terminal_layout = match self.terminals.layout {
            TerminalLayout::Left => "left",
            TerminalLayout::Right => "right",
            TerminalLayout::Top => "top",
            TerminalLayout::Bottom => "bottom",
        };
        let next = LayoutState {
            show_explorer: self.show_explorer,
            show_editor: self.right_pane == RightPane::Editor,
            explorer_width: self.explorer_width,
            split_ratio: self.split_ratio,
            terminal_layout: terminal_layout.to_string(),
        };
        if self.last_saved_layout.as_ref() == Some(&next) {
            return;
        }
        if save_layout_state(self.workspace.data_dir(), &next).is_ok() {
            self.last_saved_layout = Some(next);
        }
    }

    pub(crate) fn update_prefs(&mut self, mutate: impl FnOnce(&mut AppPreferences)) {
        if self.prefs_load_error.is_some() {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Preferences file is corrupt — retry or Reset all in Settings",
            );
            return;
        }
        mutate(&mut self.prefs);
        self.apply_prefs_to_components();
        self.terminals
            .send_thinking_toggle(self.prefs.show_thinking);
        self.persist_preferences_if_healthy();
    }

    pub(crate) fn reset_preferences(&mut self, tx: &mut Tx) {
        let open_projects = self.prefs.open_projects.clone();
        let active_project = self.prefs.active_project.clone();
        if let Some(srv) = self.mcp_ui.companion.server.take() {
            srv.stop();
        }
        self.prefs = default_app_preferences();
        self.prefs.open_projects = open_projects;
        self.prefs.active_project = active_project;
        self.prefs_load_error = None;
        self.expanded_sound_event = None;
        self.shortcut_recorder = ShortcutRecorderState::default();
        self.explorer_width = 236.0;
        self.split_ratio = 0.5;
        self.terminals.layout = TerminalLayout::Left;
        self.mcp_ui.companion.port_input = TextEdit::new("");
        self.refresh_companion_status();
        self.apply_prefs_to_components();
        self.terminals
            .send_thinking_toggle(self.prefs.show_thinking);
        self.persist_preferences_if_healthy();
        self.save_layout_prefs();
        tx.set_color_scheme(ColorScheme::Dark);
    }

    pub(crate) fn default_terminal_cwd(&self) -> PathBuf {
        self.active_root().unwrap_or_else(|| {
            resolve_fallback_terminal_cwd(
                std::env::current_dir().ok(),
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from),
            )
        })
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

    pub(crate) fn clamp_explorer_scroll(&mut self) {
        let total_height = (self.cached_tree.len() as f32) * crate::explorer::EXPLORER_ROW_PITCH;
        let vp_h = if self.explorer_viewport_h <= 0.0 {
            240.0
        } else {
            self.explorer_viewport_h
        };
        let max_scroll = (total_height - vp_h).max(0.0);
        self.explorer_scroll_y = self.explorer_scroll_y.clamp(0.0, max_scroll);
    }

    pub(crate) fn scroll_explorer_by(&mut self, dy: f32) {
        let total_height = (self.cached_tree.len() as f32) * crate::explorer::EXPLORER_ROW_PITCH;
        let vp_h = if self.explorer_viewport_h <= 0.0 {
            240.0
        } else {
            self.explorer_viewport_h
        };
        let max_scroll = (total_height - vp_h).max(0.0);
        self.explorer_scroll_y = (self.explorer_scroll_y - dy).clamp(0.0, max_scroll);
    }

    pub(crate) fn refresh_tree(&mut self) {
        let Some(project) = self.workspace.active_project() else {
            self.bg_tree.cancel();
            self.cached_tree.clear();
            self.explorer_scroll_y = 0.0;
            return;
        };
        if let Some(wake) = self.bg_wake.clone() {
            self.bg_tree.dispatch(
                project.storage_key.clone(),
                project.root.clone(),
                self.explorer_filter.text.clone(),
                self.expanded_dirs.clone(),
                project.mine_paths.clone(),
                MAX_TREE_ENTRIES,
                wake,
            );
            return;
        }
        self.cached_tree = scan_tree(
            &project.root,
            &self.explorer_filter.text,
            &self.expanded_dirs,
            &project.mine_paths,
            MAX_TREE_ENTRIES,
        );
        self.clamp_explorer_scroll();
    }

    pub(crate) fn open_project_dir(&mut self, dir: &Path) -> Result<(), String> {
        let carry_explorer = self.workspace.projects().is_empty()
            && self.editor_project_key == GENERAL_WORKSPACE_KEY
            && self.show_explorer;
        let idx = self
            .workspace
            .open_project(dir)
            .map_err(|e| e.to_string())?;
        self.workspace.set_active(idx);
        self.swap_editor_for_active_project();
        if carry_explorer {
            self.show_explorer = true;
            if let Some(gen_ui) = self.project_ui.get_mut(GENERAL_WORKSPACE_KEY) {
                gen_ui.show_explorer = false;
            }
        }
        self.sync_watcher_roots();
        self.refresh_after_project_switch(false);
        if let Some(project) = self.workspace.active_project() {
            let key = project.storage_key.clone();
            let root = project.root.clone();
            if let Some(writer) = &self.bg_draft_writer {
                writer.flush_sync();
            }
            let drafts = self.drafts.load_drafts(&key);
            for (rel_path, content) in drafts {
                if validate_rel_path(&rel_path).is_err() {
                    continue;
                }
                let disk_text = WorkspaceManager::read_text_file(&root, &rel_path).ok();
                self.editor
                    .open_text(&rel_path, disk_text.as_deref().unwrap_or(&content), false);
                if let Some(tab) = self.editor.tabs.last_mut() {
                    if let EditorContent::Code { edit, .. } = &mut tab.content {
                        **edit = TextEdit::new(&content);
                    }
                    tab.dirty = disk_text.as_deref() != Some(content.as_str());
                    tab.disk_conflict = disk_text.is_none();
                }
            }
        }
        self.persist_preferences_if_healthy();
        Ok(())
    }

    pub(crate) fn sync_preview_visibility(&mut self) {
        self.previews.sync_tab_visibility(
            self.right_pane == RightPane::Preview && !self.terminal_fullscreen,
        );
    }

    pub(crate) fn set_terminal_fullscreen(&mut self, fullscreen: bool) {
        self.terminal_fullscreen = fullscreen;
        self.sync_preview_visibility();
    }

    pub(crate) fn open_file(&mut self, rel_path: &str, preview: bool) {
        let _ = self.open_file_with_focus(rel_path, preview, true);
    }

    pub(crate) fn open_file_with_focus(
        &mut self,
        rel_path: &str,
        preview: bool,
        focus_editor: bool,
    ) -> bool {
        if Path::new(rel_path).is_absolute() {
            return self.open_path_with_focus(Path::new(rel_path), preview, focus_editor);
        }
        let Some(root) = self.active_root() else {
            return false;
        };
        let opened = match classify_media(rel_path) {
            MediaKind::Image => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_image(rel_path, bytes);
                    true
                }
                Err(err) => {
                    self.push_toast(
                        crate::notifications::ToastTone::Error,
                        format!("Open image failed: {err}"),
                    );
                    false
                }
            },
            MediaKind::Pdf => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_pdf(rel_path, bytes);
                    true
                }
                Err(err) => {
                    self.push_toast(
                        crate::notifications::ToastTone::Error,
                        format!("Open PDF failed: {err}"),
                    );
                    false
                }
            },
            MediaKind::Text => match WorkspaceManager::read_text_file(&root, rel_path) {
                Ok(text) => {
                    let idx = self.editor.open_text(rel_path, &text, preview);
                    if let Some(tab) = self.editor.tabs.get(idx)
                        && let EditorContent::Code {
                            language, version, ..
                        } = &tab.content
                    {
                        self.lsp
                            .did_open(&root, rel_path, language, *version, &text);
                    }
                    true
                }
                Err(err) => {
                    self.push_toast(
                        crate::notifications::ToastTone::Error,
                        format!("Open failed: {err}"),
                    );
                    false
                }
            },
        };
        if !opened {
            return false;
        }
        self.set_right_pane(RightPane::Editor);
        if focus_editor {
            self.set_terminal_fullscreen(false);
            self.active_pane = ActivePane::Editor;
        }
        true
    }

    /// Canonical entry point for opening any absolute filesystem path: routes in-project files
    /// through `open_file_with_focus` (LSP/drafts/leases) and external files through
    /// `open_external_file`.
    pub(crate) fn open_path_with_focus(
        &mut self,
        abs_path: &Path,
        preview: bool,
        focus_editor: bool,
    ) -> bool {
        let canon = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
        if let Some(root) = self.active_root() {
            let canon_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
            if let Ok(rel) = canon
                .strip_prefix(&canon_root)
                .or_else(|_| canon.strip_prefix(&root))
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                return self.open_file_with_focus(&rel_str, preview, focus_editor);
            }
        }
        self.open_external_file(&canon, preview, focus_editor)
    }

    pub(crate) fn open_external_file(
        &mut self,
        abs_path: &Path,
        preview: bool,
        focus_editor: bool,
    ) -> bool {
        let canon = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
        match std::fs::metadata(&canon) {
            Ok(meta) if meta.is_file() => {}
            Ok(_) => {
                self.push_toast(
                    crate::notifications::ToastTone::Warning,
                    format!("Not a file: {}", canon.display()),
                );
                return false;
            }
            Err(err) => {
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Open failed ({}): {err}", canon.display()),
                );
                return false;
            }
        }
        let key = canon.to_string_lossy().replace('\\', "/");
        let existing_idx = self.editor.tabs.iter().position(|t| t.rel_path == key);
        let opened = match classify_media(&key) {
            MediaKind::Image => {
                if let Some(idx) = existing_idx {
                    self.editor.active = Some(idx);
                    true
                } else {
                    match std::fs::read(&canon) {
                        Ok(bytes) => {
                            self.editor.open_image(&key, bytes);
                            true
                        }
                        Err(err) => {
                            self.push_toast(
                                crate::notifications::ToastTone::Error,
                                format!("Open image failed: {err}"),
                            );
                            false
                        }
                    }
                }
            }
            MediaKind::Pdf => {
                if let Some(idx) = existing_idx {
                    self.editor.active = Some(idx);
                    true
                } else {
                    match std::fs::read(&canon) {
                        Ok(bytes) => {
                            self.editor.open_pdf(&key, bytes);
                            true
                        }
                        Err(err) => {
                            self.push_toast(
                                crate::notifications::ToastTone::Error,
                                format!("Open PDF failed: {err}"),
                            );
                            false
                        }
                    }
                }
            }
            MediaKind::Text => match std::fs::read_to_string(&canon) {
                Ok(text) => {
                    if existing_idx.is_some() {
                        self.editor.apply_disk_change(&key, &text);
                    }
                    self.editor.open_text(&key, &text, preview);
                    true
                }
                Err(err) => {
                    self.push_toast(
                        crate::notifications::ToastTone::Error,
                        format!("Open failed: {err}"),
                    );
                    false
                }
            },
        };
        if !opened {
            return false;
        }
        self.set_right_pane(RightPane::Editor);
        if focus_editor {
            self.set_terminal_fullscreen(false);
            self.active_pane = ActivePane::Editor;
        }
        true
    }

    pub(crate) fn on_after_editor_edit(&mut self) {
        let Some((rel_path, language, version, is_dirty)) = self.editor.sync_dirty_after_edit()
        else {
            return;
        };
        if Path::new(&rel_path).is_absolute() {
            return;
        }
        if let Some(project) = self.workspace.active_project() {
            let root = project.root.clone();
            let storage_key = project.storage_key.clone();
            if let Some(text) = self.editor.active_code_text() {
                self.lsp
                    .did_change(&root, &rel_path, &language, version, text);
                let draft_body = is_dirty.then(|| text.to_string());
                self.queue_draft_update(storage_key, rel_path, draft_body);
            }
        }
    }

    pub(crate) fn save_active_file(&mut self) {
        let Some(tab) = self.editor.active_tab() else {
            return;
        };
        if tab.read_only {
            self.push_toast(
                crate::notifications::ToastTone::Warning,
                "Snapshot tab is read-only",
            );
            return;
        }
        let EditorContent::Code { edit, language, .. } = &tab.content else {
            return;
        };
        let to_save = vec![(tab.rel_path.clone(), edit.text.clone(), language.clone())];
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
            to_save,
        ) {
            self.push_toast(crate::notifications::ToastTone::Error, err);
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
                self.push_toast(crate::notifications::ToastTone::Error, err.to_string());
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
                self.push_toast(
                    crate::notifications::ToastTone::Error,
                    format!("Create failed: {err}"),
                );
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
            self.sync_terminal_review_scopes();
            let active = self.active_root();
            let mut affected_roots: Vec<PathBuf> = Vec::new();
            for ev in fs_events {
                if !affected_roots.contains(&ev.project_root) {
                    affected_roots.push(ev.project_root.clone());
                }
                if active.as_ref() == Some(&ev.project_root)
                    && self
                        .editor
                        .tabs
                        .iter()
                        .any(|t| !t.read_only && t.rel_path == ev.rel_path)
                {
                    if let Ok(text) =
                        WorkspaceManager::read_text_file(&ev.project_root, &ev.rel_path)
                    {
                        self.editor.apply_disk_change(&ev.rel_path, &text);
                    } else if !ev.project_root.join(&ev.rel_path).exists() {
                        self.apply_editor_disk_deleted(&ev.rel_path);
                    }
                }
                let proj_key = self
                    .workspace
                    .projects()
                    .iter()
                    .find(|p| p.root == ev.project_root)
                    .map(|p| p.storage_key.as_str());
                if let Some(key) = proj_key {
                    let busy_tids: Vec<String> = self
                        .terminals
                        .tabs
                        .iter()
                        .filter(|t| {
                            t.project_key == key
                                && self
                                    .terminals
                                    .activity
                                    .activity_for(&t.id)
                                    .is_some_and(|a| a.run_active)
                        })
                        .map(|t| t.id.clone())
                        .collect();
                    for tid in busy_tids {
                        self.timeline
                            .record_disk_change(&tid, &ev.project_root, &ev.rel_path);
                    }
                }
            }
            self.refresh_tree();
            self.refresh_git_review_status();
            self.refresh_review_hunks();
            self.verify.invalidate_for_roots(
                &affected_roots,
                "Workspace files changed after the last verify run.",
            );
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
        if self.editor.poll_background() {
            changed = true;
        }
        for ed in self.project_editors.values_mut() {
            if ed.poll_background() {
                changed = true;
            }
        }
        if let Some((key, nodes)) = self.bg_tree.poll()
            && key == self.active_project_key()
        {
            self.cached_tree = nodes;
            self.clamp_explorer_scroll();
            changed = true;
        }
        if let Some((scope, root, snap)) = self.bg_review.poll()
            && self.timeline.reconcile_git_snapshot(&scope, &root, &snap)
        {
            self.refresh_review_hunks();
            changed = true;
        }
        if self.explorer_content.poll_bg() {
            changed = true;
        }
        if crate::subagent_inspector::poll_subagent_inspector(self) {
            changed = true;
        }
        if let Some(writer) = &self.bg_draft_writer
            && let Some(err) = writer.poll_error()
        {
            self.push_toast(crate::notifications::ToastTone::Error, err);
            changed = true;
        }
        {
            let prev_sessions: Vec<(String, String)> = self
                .previews
                .sessions()
                .iter()
                .map(|s| (s.state.preview_id.clone(), s.state.project_id.clone()))
                .collect();
            let preview_poll = self.previews.poll_detailed();
            let rpc_changed = self.poll_bg_preview_rpc();
            let pixels_changed = self.sync_preview_pixels();
            if preview_poll.state_changed || rpc_changed {
                self.sync_attention_and_notifications();
            }
            if preview_poll.state_changed || rpc_changed || pixels_changed {
                changed = true;
            }
            if preview_poll.state_changed && !prev_sessions.is_empty() {
                let removed: Vec<(String, String)> = {
                    let live_ids: HashSet<&str> = self
                        .previews
                        .sessions()
                        .iter()
                        .map(|s| s.state.preview_id.as_str())
                        .collect();
                    prev_sessions
                        .into_iter()
                        .filter(|(pid, _)| !live_ids.contains(pid.as_str()))
                        .collect()
                };
                if !removed.is_empty() {
                    let active_project = self.active_project_key();
                    for (pid, proj_id) in removed {
                        if let Some(waiters) = self.pending_cli_handoffs.remove(&pid) {
                            let open_tabs = self.previews.open_tabs_json_for_project(&proj_id);
                            for (_, tx) in waiters {
                                let _ =
                                    tx.send(selt_runtime::cli_server::CliControlResponse::ok_data(
                                        serde_json::json!({
                                            "previewId": pid,
                                            "decision": "cancel",
                                            "reason": "preview tab closed",
                                            "openTabs": open_tabs,
                                        }),
                                    ));
                            }
                        }
                        if proj_id == active_project {
                            if self.previews.visible_session_indices().is_empty() {
                                self.preview_errors_open = false;
                                if self.right_pane == RightPane::Preview {
                                    self.close_right_pane_completely();
                                    self.sync_preview_visibility();
                                    self.request_terminal_focus_if_unoccupied();
                                }
                            }
                        } else if self
                            .previews
                            .session_indices_for_project(&proj_id)
                            .is_empty()
                            && let Some(bg_ui) = self.project_ui.get_mut(&proj_id)
                        {
                            bg_ui.preview_errors_open = false;
                            if bg_ui.right_pane == RightPane::Preview {
                                bg_ui.right_pane = RightPane::None;
                            }
                        }
                    }
                    changed = true;
                }
            }
            if preview_poll.state_changed {
                self.sync_preview_visibility();
            }
        }
        if self.poll_preview_selection_export() {
            changed = true;
        }
        if self.poll_secret_clipboard_clear() {
            changed = true;
        }
        changed |= self.drain_bg_session_send_outcomes();
        changed |= self.drain_external_inbox_enqueued_notifications();
        if crate::terminal_chooser::poll_external_hooks(self) {
            self.sync_attention_and_notifications();
            changed = true;
        }
        if self.poll_cli_commands() {
            let _ = self.poll_bg_preview_rpc();
            self.sync_attention_and_notifications();
            changed = true;
        }
        if self.terminals.poll() {
            self.sync_terminal_review_scopes();
            let active_root = self.active_root();
            let mut mutated = false;
            let mut any_settled = false;
            let mut bash_finished = false;
            let mut dirty_rosters: HashSet<String> = HashSet::new();
            let sidecar_events = self.terminals.take_sidecar_events();
            for ev in &sidecar_events {
                if matches!(
                    ev.kind,
                    selt_runtime::sidecar::SidecarEventKind::AgentSettled { .. }
                ) {
                    any_settled = true;
                }
                if matches!(
                    ev.kind,
                    selt_runtime::sidecar::SidecarEventKind::ToolEnd { ref name, .. }
                        if name == "bash"
                ) {
                    bash_finished = true;
                }
                if let selt_runtime::sidecar::SidecarEventKind::SessionTitle { ref title, custom } =
                    ev.kind
                    && let Some(proj_key) = self.terminals.apply_tab_title(
                        &ev.terminal_id,
                        ev.generation,
                        title,
                        custom,
                    )
                {
                    if let Some(new_title) = self
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == ev.terminal_id)
                        .map(|t| t.title.clone())
                        && let Some(sess) =
                            self.plan_board_ui.board_sessions.iter_mut().find(|s| {
                                s.terminal_id == ev.terminal_id && s.project_key == proj_key
                            })
                    {
                        sess.title = new_title;
                    }
                    dirty_rosters.insert(proj_key);
                }
                if matches!(
                    ev.kind,
                    selt_runtime::sidecar::SidecarEventKind::ToolEnd {
                        ref name,
                        ok: true,
                        ..
                    } if matches!(
                        name.as_str(),
                        "edit" | "edit_file" | "write_file" | "patch" | "delete_file" | "rename_file"
                    )
                ) {
                    mutated = true;
                }
                let term_root = self
                    .terminal_project_root(&ev.terminal_id)
                    .or_else(|| active_root.clone());
                self.timeline.record_sidecar_event(term_root.as_deref(), ev);
                if let selt_runtime::sidecar::SidecarEventKind::ToolEnd {
                    ref name,
                    ok: true,
                    path: Some(ref raw_path),
                } = ev.kind
                    && let Some(root) = term_root.as_deref()
                {
                    let child_label = self
                        .terminals
                        .tabs
                        .iter()
                        .find(|t| t.id == ev.terminal_id)
                        .map(|t| t.title.clone())
                        .unwrap_or_else(|| ev.terminal_id.clone());
                    self.record_delegated_timeline_edit(
                        &ev.terminal_id,
                        &child_label,
                        root,
                        name,
                        raw_path,
                    );
                }
                self.handle_sidecar_workflow_event(ev);
            }
            for proj_key in dirty_rosters {
                crate::terminal_chooser::save_roster_for_project(self, &proj_key);
            }
            if mutated {
                self.verify
                    .invalidate_all("Agent edited files after the last verify run.");
            }
            self.apply_agent_edited_paths();
            for tid in self.terminals.take_bell_terminals() {
                if !self.is_terminal_focused(&tid) {
                    self.dispatch_sound_alert(SoundEvent::TerminalBell);
                }
            }
            if mutated || any_settled {
                self.refresh_git_review_status();
            }
            if mutated {
                self.refresh_review_hunks();
            }
            if bash_finished || any_settled {
                if self.subagent_inspector.open {
                    crate::subagent_inspector::refresh_inspector_list(self);
                } else {
                    crate::subagent_inspector::refresh_active_bg_job_counts(self);
                }
            }
            self.poll_exited_handoff_children();
            self.sync_attention_and_notifications();
            changed = true;
        }
        if self.shells.poll() {
            changed = true;
        }
        if self.verify.poll() {
            self.sync_attention_and_notifications();
            let tids: Vec<String> = self.terminals.tabs.iter().map(|t| t.id.clone()).collect();
            for tid in tids {
                self.notify_verify_finished(&tid);
                self.finalize_plan_after_verify(&tid);
            }
            changed = true;
        }
        changed |= self.poll_block_f_workflows();
        changed |= self.poll_external_inbox_delivery();
        changed |= self.poll_inbox_read_results();
        changed |= self.poll_app_update();
        changed |= self.flush_pending_drafts(false);
        changed |= self.step_timeline_replay();
        if let Some(rx) = &self.commit_draft_rx
            && let Ok(draft) = rx.try_recv()
        {
            self.commit_draft_rx = None;
            self.apply_async_commit_draft(draft);
            changed = true;
        }
        changed |= self.expire_old_toasts();
        if let Some(rx) = &self.github_intake_rx
            && let Ok(res) = rx.try_recv()
        {
            self.github_intake_rx = None;
            if self.active_modal == ActiveModal::Github {
                self.apply_github_intake_result(res);
            } else {
                if self.bg_wake.is_some() && self.terminals.tabs.is_empty() {
                    let cwd = self.default_terminal_cwd();
                    self.spawn_default_shell(cwd);
                }
                self.last_preview_draft = Some(res.draft.clone());
                self.terminals.send_paste(&res.draft);
                self.set_terminal_fullscreen(false);
                self.show_terminal = true;
                self.active_pane = ActivePane::Terminal;
            }
            changed = true;
        }
        changed
    }

    pub(crate) fn session_claim_root(
        &self,
        session_file: Option<&std::path::Path>,
    ) -> Option<PathBuf> {
        let root = session_file?.parent()?.parent()?.parent()?;
        if root.starts_with(self.workspace.data_dir())
            || self.workspace.data_dir() == default_data_dir()
        {
            Some(root.to_path_buf())
        } else {
            None
        }
    }

    pub(crate) fn active_project_key(&self) -> String {
        self.workspace
            .active_project()
            .map(|p| p.storage_key.clone())
            .unwrap_or_else(|| GENERAL_WORKSPACE_KEY.to_string())
    }
}
