//! Application state, lifecycle actions, background polling, and command execution.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rune::{Pixels, TextEdit, Tx, Waker};
use selt_editor::kit::{MediaKind, classify_media};
use selt_editor::model::{EditorContent, EditorDiagnostic};
use selt_editor::tabs::EditorState;
use selt_runtime::drafts::DraftStore;
use selt_runtime::leases::LeaseManager;
use selt_runtime::lsp::{LspDiagnosticSeverity, LspManager};
use selt_runtime::preview::WebPreviewManager;
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::watcher::ProjectWatcher;
use selt_runtime::workspace::{TreeNode, WorkspaceManager, scan_tree, validate_rel_path};
use selt_shared::preferences::{AppPreferences, default_app_preferences};
use selt_terminal::state::{TerminalLayout, TerminalManager};

use crate::explorer::NewEntryKind;
use crate::palette::{PaletteMode, PaletteState};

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
    pub(crate) lsp: LspManager,
    pub(crate) editor: EditorState,
    pub(crate) terminals: TerminalManager,
    pub(crate) active_branch: Option<String>,
    pub(crate) cached_tree: Vec<TreeNode>,
    pub(crate) explorer_filter: TextEdit,
    pub(crate) expanded_dirs: HashSet<String>,
    pub(crate) new_entry_kind: Option<NewEntryKind>,
    pub(crate) new_entry_input: TextEdit,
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
    pub(crate) attention_open: bool,
    pub(crate) settings_open: bool,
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
            lsp: LspManager::new(None),
            editor: EditorState::default(),
            terminals: TerminalManager::new(Some(events_dir)),
            active_branch: None,
            cached_tree: Vec::new(),
            explorer_filter: TextEdit::new(""),
            expanded_dirs: HashSet::new(),
            new_entry_kind: None,
            new_entry_input: TextEdit::new(""),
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
            show_explorer: true,
            show_terminal: true,
            show_editor: true,
            show_preview: false,
            attention_open: false,
            settings_open: false,
            status_message: None,
        }
    }

    pub(crate) fn from_cli_args() -> Self {
        let mut state = Self::default();
        state.prefs = state.workspace.load_preferences();
        let saved_open = state.prefs.open_projects.clone();
        let saved_active = state.prefs.active_project.clone();
        state.editor.word_wrap = state.prefs.word_wrap;
        state.editor.show_minimap = state.prefs.minimap;
        state.editor.font_size = state.prefs.editor_font_size;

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
        self.watcher = ProjectWatcher::new(Some(wake.clone())).ok();
        self.lsp = LspManager::new(Some(wake.clone()));
        self.editor.set_waker(wake.clone());
        self.previews.set_waker(wake.clone());
        self.terminals.set_waker(wake);
        self.editor.word_wrap = self.prefs.word_wrap;
        self.editor.show_minimap = self.prefs.minimap;
        self.editor.font_size = self.prefs.editor_font_size;
        self.sync_watcher_roots();

        let is_headless_scene = std::env::args().any(|a| a == "--snap" || a == "--scene");
        if !is_headless_scene && self.terminals.tabs.is_empty() {
            let cwd = self.default_terminal_cwd();
            let _ = self.terminals.spawn_shell(cwd);
        }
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
        self.sync_watcher_roots();
        self.refresh_active_branch();
        self.refresh_tree();
        if let Some(project) = self.workspace.active_project() {
            let drafts = self.drafts.load_drafts(&project.storage_key);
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

    pub(crate) fn run_command(&mut self, cmd: &str, tx: &mut Tx) {
        self.palette.close();
        match cmd {
            "toggle-explorer" => self.show_explorer = !self.show_explorer,
            "toggle-terminal" => self.show_terminal = !self.show_terminal,
            "toggle-editor" => self.show_editor = !self.show_editor,
            "save" => self.save_active_file(),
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
            "layout-terminal-left" => self.terminals.layout = TerminalLayout::Left,
            "layout-terminal-right" => self.terminals.layout = TerminalLayout::Right,
            "layout-terminal-top" => self.terminals.layout = TerminalLayout::Top,
            "layout-terminal-bottom" => self.terminals.layout = TerminalLayout::Bottom,
            "open-web-preview" => {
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

    pub(crate) fn poll_background(&mut self) -> bool {
        let mut changed = false;
        let fs_events = self
            .watcher
            .as_mut()
            .map(ProjectWatcher::drain_events)
            .unwrap_or_default();
        if !fs_events.is_empty() {
            let active = self.active_root();
            for ev in fs_events {
                if active.as_ref() == Some(&ev.project_root)
                    && let Ok(text) =
                        WorkspaceManager::read_text_file(&ev.project_root, &ev.rel_path)
                {
                    self.editor.apply_disk_change(&ev.rel_path, &text);
                }
            }
            self.refresh_tree();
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
        if self.terminals.poll() {
            changed = true;
        }
        changed
    }

    pub(crate) fn active_project_key(&self) -> String {
        self.workspace
            .active_project()
            .map(|p| p.storage_key.clone())
            .unwrap_or_else(|| "default".to_string())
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

    pub(crate) fn seed_preview_scene(&mut self) {
        self.seed_workspace_scene();
        self.previews.seed_demo_preview(
            "selt-demo",
            "http://localhost:3000/dashboard",
            "Selt Demo Preview",
        );
        self.show_preview = true;
        let _ = self.sync_preview_pixels();
    }

    pub(crate) fn seed_workspace_scene(&mut self) {
        self.workspace
            .seed_demo_project("selt-demo", PathBuf::from("~/projects/selt-demo"));
        self.active_branch = Some("main".to_string());
        self.expanded_dirs.insert("src".to_string());
        if self.terminals.tabs.is_empty() {
            let term_id = self.terminals.seed_demo_tab(
                "Agent (core) · term-1",
                b"\x1b[33mselt\x1b[0m ~/pi-editor $ cargo test -p selt-terminal\r\n\
                  \x1b[32m    Finished\x1b[0m `test` profile in 0.04s\r\n\
                  test emulator::ansi_and_alt_screen ... \x1b[32mok\x1b[0m\r\n\
                  test pty_session::spawn_and_exit   ... \x1b[32mok\x1b[0m\r\n\
                  \r\n\
                  \x1b[33m>\x1b[0m Ready for prompt ",
            );
            self.terminals.activity.apply_sidecar_event(&SidecarEvent {
                terminal_id: term_id,
                generation: 1,
                kind: SidecarEventKind::AgentSettled {
                    outcome: Some("ok".to_string()),
                },
            });
        }
        self.cached_tree = vec![
            TreeNode {
                rel_path: "src".into(),
                name: "src".into(),
                is_dir: true,
                depth: 0,
                is_mine: false,
            },
            TreeNode {
                rel_path: "src/main.rs".into(),
                name: "main.rs".into(),
                is_dir: false,
                depth: 1,
                is_mine: true,
            },
            TreeNode {
                rel_path: "Cargo.toml".into(),
                name: "Cargo.toml".into(),
                is_dir: false,
                depth: 0,
                is_mine: false,
            },
        ];
        self.editor.open_text(
            "src/main.rs",
            "fn main() {\n    let greeting = \"Selt + Rune\";\n    println!(\"{greeting}\");\n}\n",
            false,
        );
        self.editor.set_diagnostics(
            "src/main.rs",
            vec![EditorDiagnostic {
                line: 1,
                col: 8,
                is_error: false,
                message: "example diagnostic from rust-analyzer".into(),
                source: Some("rust-analyzer".into()),
            }],
        );
    }
}
