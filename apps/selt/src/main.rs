//! Selt desktop shell rendered natively via `anomalyco/rune`.

#![forbid(unsafe_code)]

mod explorer;
mod palette;
mod theme;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use rune::tok::{TextStyle, radius, space, type_};
use rune::{AppSpec, Cx, El, Key, KeyEvent, TextEdit, Tx, Waker, col, el, row, text};
use selt_editor::kit::{MediaKind, classify_media};
use selt_editor::model::{EditorContent, EditorDiagnostic};
use selt_editor::tabs::EditorState;
use selt_editor::view::{EditorHooks, editor_pane};
use selt_runtime::drafts::DraftStore;
use selt_runtime::leases::LeaseManager;
use selt_runtime::lsp::{LspDiagnosticSeverity, LspManager};
use selt_runtime::watcher::ProjectWatcher;
use selt_runtime::workspace::{TreeNode, WorkspaceManager, scan_tree};
use selt_shared::preferences::{AppPreferences, ThemeId, default_app_preferences};

use explorer::{ExplorerHooks, ExplorerProps, NewEntryKind, project_rail};
use palette::{PaletteHooks, PaletteMode, PaletteState, palette_overlay};
use theme::{SeltPalette, palette};

const MAX_TREE_ENTRIES: usize = 2_000;

fn default_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".selt").join("app")
}

struct AppState {
    prefs: AppPreferences,
    workspace: WorkspaceManager,
    leases: LeaseManager,
    watcher: Option<ProjectWatcher>,
    drafts: DraftStore,
    lsp: LspManager,
    editor: EditorState,
    cached_tree: Vec<TreeNode>,
    explorer_filter: TextEdit,
    expanded_dirs: HashSet<String>,
    new_entry_kind: Option<NewEntryKind>,
    new_entry_input: TextEdit,
    palette: PaletteState,
    show_explorer: bool,
    show_terminal: bool,
    show_editor: bool,
    status_message: Option<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self::with_data_dir(default_data_dir())
    }
}

impl AppState {
    fn with_data_dir(data_dir: PathBuf) -> Self {
        let workspace = WorkspaceManager::new(data_dir.clone());
        let prefs = default_app_preferences();
        Self {
            prefs,
            workspace,
            leases: LeaseManager::new(),
            watcher: None,
            drafts: DraftStore::new(data_dir),
            lsp: LspManager::new(None),
            editor: EditorState::default(),
            cached_tree: Vec::new(),
            explorer_filter: TextEdit::new(""),
            expanded_dirs: HashSet::new(),
            new_entry_kind: None,
            new_entry_input: TextEdit::new(""),
            palette: PaletteState::default(),
            show_explorer: true,
            show_terminal: true,
            show_editor: true,
            status_message: None,
        }
    }

    fn from_cli_args() -> Self {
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

    fn attach_waker(&mut self, waker: Waker) {
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || waker());
        self.watcher = ProjectWatcher::new(Some(wake.clone())).ok();
        self.lsp = LspManager::new(Some(wake.clone()));
        self.editor.set_waker(wake);
        self.editor.word_wrap = self.prefs.word_wrap;
        self.editor.show_minimap = self.prefs.minimap;
        self.editor.font_size = self.prefs.editor_font_size;
        self.sync_watcher_roots();
    }

    fn sync_watcher_roots(&mut self) {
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

    fn active_root(&self) -> Option<PathBuf> {
        self.workspace.active_project().map(|p| p.root.clone())
    }

    fn refresh_tree(&mut self) {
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

    fn open_project_dir(&mut self, dir: &Path) -> Result<(), String> {
        let idx = self
            .workspace
            .open_project(dir)
            .map_err(|e| e.to_string())?;
        self.workspace.set_active(idx);
        self.expanded_dirs.clear();
        self.sync_watcher_roots();
        self.refresh_tree();
        if let Some(project) = self.workspace.active_project() {
            let drafts = self.drafts.load_drafts(&project.storage_key);
            for (rel_path, content) in drafts {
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

    fn open_file(&mut self, rel_path: &str, preview: bool) {
        let Some(root) = self.active_root() else {
            return;
        };
        match classify_media(rel_path) {
            MediaKind::Image => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_image(rel_path, bytes);
                    self.show_editor = true;
                }
                Err(err) => self.status_message = Some(format!("Open image failed: {err}")),
            },
            MediaKind::Pdf => match WorkspaceManager::read_bytes(&root, rel_path) {
                Ok(bytes) => {
                    self.editor.open_pdf(rel_path, bytes);
                    self.show_editor = true;
                }
                Err(err) => self.status_message = Some(format!("Open PDF failed: {err}")),
            },
            MediaKind::Text => match WorkspaceManager::read_text_file(&root, rel_path) {
                Ok(text) => {
                    let idx = self.editor.open_text(rel_path, &text, preview);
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

    fn on_after_editor_edit(&mut self) {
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

    fn save_active_file(&mut self) {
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

    fn create_new_entry(&mut self) {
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
        let res = match kind {
            NewEntryKind::File => WorkspaceManager::create_file(&root, &rel_path),
            NewEntryKind::Folder => WorkspaceManager::create_folder(&root, &rel_path),
        };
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

    fn run_command(&mut self, cmd: &str, tx: &mut Tx) {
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
            _ => {
                self.status_message = Some(format!("Command: {cmd}"));
            }
        }
    }

    fn poll_background(&mut self) -> bool {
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
        changed
    }

    fn seed_workspace_scene(&mut self) {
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

fn pane_header(title: &'static str, badge: &'static str, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.5, 500.0).mono();
    row()
        .w_full()
        .h(34.0)
        .px(space::S3)
        .center_y()
        .gap(space::S2)
        .fill(p.bg_panel)
        .border_sides([0.0, 0.0, 1.0, 0.0], p.border)
        .child(
            el().px(space::S2)
                .h(22.0)
                .center_y()
                .radius(radius::SM)
                .fill(p.bg_raised)
                .border(1.0, p.border)
                .child(text(title).font(mono).color(p.text)),
        )
        .child(text(badge).font(type_::LABEL).color(p.text_dim))
}

fn terminal_pane(p: SeltPalette) -> El {
    let mono = TextStyle::new(13.0, 400.0).mono();
    col()
        .key("terminal-pane")
        .grow(1.0)
        .min_w(0.0)
        .h_full()
        .fill(p.bg)
        .border_sides([0.0, 1.0, 0.0, 0.0], p.border)
        .child(pane_header("Agent (core)", "term-1", p))
        .child(
            col()
                .grow(1.0)
                .w_full()
                .center()
                .gap(space::S2)
                .padding(space::S6)
                .child(
                    text("Run /login and /models to start")
                        .font(mono)
                        .color(p.text),
                )
                .child(
                    text("Native Rune GPU shell — terminal arrives in Phase 2")
                        .font(type_::BODY)
                        .color(p.text_dim),
                ),
        )
}

fn status_bar(state: &AppState, p: SeltPalette) -> El {
    let mono = TextStyle::new(11.0, 500.0).mono();
    let mut left = row().center_y().gap(space::S2);
    if !state.show_explorer {
        left = left.child(
            el().key("restore-explorer")
                .role("button")
                .label("Show explorer")
                .focusable(true)
                .h(18.0)
                .px(space::S2)
                .center()
                .radius(4.0)
                .fill(p.bg_raised)
                .hover(p.bg_hover)
                .border(1.0, p.border)
                .on_press(|s: &mut AppState| s.show_explorer = true)
                .child(
                    text("Explorer")
                        .font(type_::LABEL)
                        .color(p.text)
                        .a11y_hidden(),
                ),
        );
    }
    left = left.child(
        text(format!("Theme: {}", state.prefs.theme.label()))
            .font(mono)
            .color(p.text_dim),
    );
    if let Some(msg) = &state.status_message {
        left = left.child(text(msg.clone()).font(mono).color(p.text_dim).truncate());
    }

    row()
        .key("status-bar")
        .w_full()
        .h(26.0)
        .px(space::S3)
        .center_y()
        .justify_between()
        .fill(p.bg_panel)
        .border_sides([1.0, 0.0, 0.0, 0.0], p.border)
        .child(left)
        .child(text("Selt 0.2.0 · Rune").font(mono).color(p.accent))
}

fn explorer_hooks() -> ExplorerHooks<AppState> {
    ExplorerHooks {
        on_open_folder_picked: Rc::new(|s, path, _| {
            if let Err(err) = s.open_project_dir(&path) {
                s.status_message = Some(err);
            }
        }),
        on_hide_explorer: Rc::new(|s, _| s.show_explorer = false),
        on_select_project: Rc::new(|s, idx, _| {
            if s.workspace.set_active(idx) {
                s.expanded_dirs.clear();
                s.refresh_tree();
            }
        }),
        on_close_project: Rc::new(|s, idx, _| {
            s.workspace.close_project(idx);
            s.sync_watcher_roots();
            s.refresh_tree();
        }),
        get_filter_mut: Rc::new(|s| &mut s.explorer_filter),
        on_filter_change: Rc::new(|s, _| s.refresh_tree()),
        on_refresh_tree: Rc::new(|s, _| s.refresh_tree()),
        on_start_new_entry: Rc::new(|s, kind, _| {
            s.new_entry_kind = Some(kind);
            s.new_entry_input = TextEdit::new("");
        }),
        get_new_entry_mut: Rc::new(|s| &mut s.new_entry_input),
        on_confirm_new_entry: Rc::new(|s, _| s.create_new_entry()),
        on_cancel_new_entry: Rc::new(|s, _| {
            s.new_entry_kind = None;
            s.new_entry_input = TextEdit::new("");
        }),
        on_toggle_dir: Rc::new(|s, rel, _| {
            if !s.expanded_dirs.remove(&rel) {
                s.expanded_dirs.insert(rel);
            }
            s.refresh_tree();
        }),
        on_open_file: Rc::new(|s, rel, _| s.open_file(&rel, true)),
        on_select_theme: Rc::new(|s, theme, _| {
            s.prefs.theme = theme;
            let _ = s.workspace.save_preferences(&s.prefs);
        }),
    }
}

fn editor_hooks() -> EditorHooks<AppState> {
    EditorHooks {
        get: Rc::new(|s| &s.editor),
        get_mut: Rc::new(|s| &mut s.editor),
        on_activate_tab: Rc::new(|s, idx, _| {
            if idx < s.editor.tabs.len() {
                s.editor.active = Some(idx);
            }
        }),
        on_close_tab: Rc::new(|s, idx, _| {
            if let Some((rel_path, language)) = s.editor.close_tab(idx)
                && let Some(root) = s.active_root()
            {
                s.lsp.did_close(&root, &rel_path, &language);
            }
        }),
        on_save_active: Rc::new(|s, _| s.save_active_file()),
        on_after_edit: Rc::new(|s, _| s.on_after_editor_edit()),
    }
}

fn palette_hooks() -> PaletteHooks<AppState> {
    PaletteHooks {
        get_query_mut: Rc::new(|s| &mut s.palette.query),
        on_query_change: Rc::new(|s, _| {
            let root = s.active_root();
            s.palette.refresh_results(root.as_deref());
        }),
        on_switch_mode: Rc::new(|s, mode, _| {
            let root = s.active_root();
            s.palette.open_with(mode, root.as_deref());
        }),
        on_close: Rc::new(|s, _| s.palette.close()),
        on_run_command: Rc::new(|s, cmd, tx| s.run_command(cmd, tx)),
        on_open_file: Rc::new(|s, rel, _| {
            s.palette.close();
            s.open_file(&rel, false);
        }),
    }
}

fn view(state: &AppState, _cx: &mut Cx<AppState>) -> El {
    let p = palette(state.prefs.theme);
    let mut workspace = row().w_full().grow(1.0).min_h(0.0);

    if state.show_explorer {
        let props = ExplorerProps {
            theme: state.prefs.theme,
            projects: state.workspace.projects(),
            active_project: state.workspace.active_index(),
            filter_edit: &state.explorer_filter,
            new_entry_kind: state.new_entry_kind,
            new_entry_edit: &state.new_entry_input,
            tree: &state.cached_tree,
        };
        workspace = workspace.child(project_rail(props, p, &explorer_hooks()));
    }
    if state.show_terminal {
        workspace = workspace.child(terminal_pane(p));
    }
    if state.show_editor {
        workspace = workspace.child(editor_pane(state, state.prefs.theme, &editor_hooks()));
    }

    let mut root = col()
        .w_full()
        .h_full()
        .fill(p.bg)
        .child(workspace)
        .child(status_bar(state, p));

    if let Some(overlay) = palette_overlay(&state.palette, p, &palette_hooks()) {
        root = root.child(overlay);
    }
    root
}

fn handle_global_key(state: &mut AppState, event: &KeyEvent, _tx: &mut Tx) -> bool {
    if matches!(event.key, Key::Escape) {
        if state.palette.open {
            state.palette.close();
            return true;
        }
        if state.new_entry_kind.is_some() {
            state.new_entry_kind = None;
            return true;
        }
        return false;
    }
    if event.is_command('k') {
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::Commands, root.as_deref());
        return true;
    }
    if event.is_command('p') {
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::QuickOpen, root.as_deref());
        return true;
    }
    if event.is_command('f') && event.mods.alt {
        let root = state.active_root();
        state
            .palette
            .open_with(PaletteMode::ContentSearch, root.as_deref());
        return true;
    }
    if event.is_command('s') {
        state.save_active_file();
        return true;
    }
    if event.is_command('b') {
        state.show_explorer = !state.show_explorer;
        return true;
    }
    false
}

fn setup_app(state: &mut AppState, waker: Waker) {
    state.attach_waker(waker);
}

fn poll_app(state: &mut AppState, _t: f64, _tx: &mut Tx) -> bool {
    state.poll_background()
}

fn main() {
    rune::run(AppSpec::<AppState> {
        setup: Some(setup_app),
        poll: Some(poll_app),
        on_key: Some(handle_global_key),
        scenes: &[
            ("light", |s| s.prefs.theme = ThemeId::Light),
            ("high-contrast", |s| s.prefs.theme = ThemeId::HighContrast),
            ("atom", |s| s.prefs.theme = ThemeId::Atom),
            ("workspace", |s| s.seed_workspace_scene()),
            ("palette", |s| {
                s.seed_workspace_scene();
                s.palette.open_with(PaletteMode::Commands, None);
            }),
        ],
        ..AppSpec::new("Selt", (1280.0, 800.0), AppState::from_cli_args, view)
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(prefix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "selt-ui-{prefix}-{}-{}",
            std::process::id(),
            TEST_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        fs::canonicalize(&dir).unwrap()
    }

    fn test_runtime_with(state: AppState) -> Runtime<AppState> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view, (1280.0, 800.0), env);
        rt.frame(0.0);
        rt
    }

    fn test_runtime() -> Runtime<AppState> {
        let data_dir = temp_dir("state");
        test_runtime_with(AppState::with_data_dir(data_dir))
    }

    #[test]
    fn default_layout_renders_all_primary_panes() {
        let rt = test_runtime();
        assert!(rt.presented("project-rail").is_some());
        assert!(rt.presented("terminal-pane").is_some());
        assert!(rt.presented("editor-pane").is_some());
        assert!(rt.presented("status-bar").is_some());
    }

    #[test]
    fn clicking_theme_pill_switches_active_theme() {
        let mut rt = test_runtime();
        let (x, y) = rt.find("theme-light").unwrap();
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.prefs.theme, ThemeId::Light);
    }

    #[test]
    fn toggle_and_restore_explorer_updates_project_rail() {
        let mut rt = test_runtime();
        let (hx, hy) = rt.find("toggle-explorer").unwrap();
        rt.pointer_down(hx, hy);
        rt.pointer_up(hx, hy);
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.show_explorer);
        assert!(rt.find("project-rail").is_none());

        let (rx, ry) = rt.find("restore-explorer").unwrap();
        rt.pointer_down(rx, ry);
        rt.pointer_up(rx, ry);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.show_explorer);
        assert!(rt.find("project-rail").is_some());
    }

    #[test]
    fn open_project_explorer_edit_and_save_round_trip() {
        let data_dir = temp_dir("edit-data");
        let proj = temp_dir("edit-proj");
        fs::write(proj.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let mut rt = test_runtime_with(state);
        let (fx, fy) = rt.find("tree-file-lib.rs").unwrap();
        rt.pointer_down(fx, fy);
        rt.pointer_up(fx, fy);
        rt.frame(1.0 / 60.0);

        assert_eq!(
            rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
            Some("lib.rs")
        );

        rt.update(|s, _| {
            s.editor.active_text_edit_mut().unwrap().text = "pub fn v() -> i32 { 2 }\n".into();
            s.on_after_editor_edit();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.state.editor.active_tab().unwrap().dirty);

        let (sx, sy) = rt.find("editor-save").unwrap();
        rt.pointer_down(sx, sy);
        rt.pointer_up(sx, sy);
        rt.frame(1.0 / 60.0);

        assert!(!rt.state.editor.active_tab().unwrap().dirty);
        assert_eq!(
            fs::read_to_string(proj.join("lib.rs")).unwrap(),
            "pub fn v() -> i32 { 2 }\n"
        );

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn explorer_filter_narrows_tree() {
        let data_dir = temp_dir("filter-data");
        let proj = temp_dir("filter-proj");
        fs::write(proj.join("alpha.rs"), "").unwrap();
        fs::write(proj.join("beta.txt"), "").unwrap();

        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj).unwrap();

        let mut rt = test_runtime_with(state);
        assert!(rt.find("tree-file-alpha.rs").is_some());
        assert!(rt.find("tree-file-beta.txt").is_some());

        rt.update(|s, _| {
            s.explorer_filter.text = "alpha".into();
            s.refresh_tree();
        });
        rt.frame(1.0 / 60.0);

        assert!(rt.find("tree-file-alpha.rs").is_some());
        assert!(rt.find("tree-file-beta.txt").is_none());

        let _ = fs::remove_dir_all(&data_dir);
        let _ = fs::remove_dir_all(&proj);
    }

    #[test]
    fn command_palette_opens_and_executes_command() {
        let data_dir = temp_dir("pal-data");
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.palette.open_with(PaletteMode::Commands, None);

        let mut rt = test_runtime_with(state);
        rt.update(|s, _| {
            s.palette.query.text = "toggle terminal".into();
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("command-palette").is_some());
        assert!(rt.find("palette-cmd-toggle-terminal").is_some());

        rt.click("palette-cmd-toggle-terminal");

        assert!(!rt.state.palette.open);
        assert!(!rt.state.show_terminal);
        assert!(rt.find("command-palette").is_none());

        let _ = fs::remove_dir_all(&data_dir);
    }
}
