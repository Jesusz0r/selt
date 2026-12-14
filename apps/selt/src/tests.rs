//! Rune `Runtime` headless integration tests for the Selt desktop shell.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{Env, Runtime};
use selt_shared::preferences::ThemeId;
use selt_terminal::state::TerminalLayout;

use super::view;
use crate::app::AppState;
use crate::explorer::NewEntryKind;
use crate::palette::PaletteMode;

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
    assert!(rt.presented("topbar").is_some());
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("explorer-divider").is_some());
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.presented("main-split-divider").is_some());
    assert!(rt.presented("editor-pane").is_some());
    assert!(rt.presented("status-bar").is_some());
}

#[test]
fn clicking_theme_pill_switches_active_theme() {
    let mut rt = test_runtime();
    rt.click("topbar-settings");
    assert!(rt.find("settings-popover").is_some());
    rt.click("theme-light");
    assert_eq!(rt.state.prefs.theme, ThemeId::Light);
}

#[test]
fn omnibar_opens_command_palette() {
    let mut rt = test_runtime();
    rt.click("topbar-omnibar");
    assert!(rt.state.palette.open);
    assert!(rt.find("command-palette").is_some());
}

#[test]
fn toggle_and_restore_files_preserves_project_rail() {
    let mut rt = test_runtime();
    rt.click("toggle-explorer");
    assert!(!rt.state.show_explorer);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("explorer-divider").is_none());

    rt.click("restore-explorer");
    assert!(rt.state.show_explorer);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("explorer-divider").is_some());
}

#[test]
fn minimize_and_restore_editor_and_terminal_panes() {
    let mut rt = test_runtime();

    rt.click("editor-minimize");
    assert!(!rt.state.show_editor);
    assert!(rt.find("editor-pane").is_none());
    assert!(rt.find("main-split-divider").is_none());
    assert!(rt.presented("restore-editor").is_some());

    rt.click("restore-editor");
    assert!(rt.state.show_editor);
    assert!(rt.presented("editor-pane").is_some());
    assert!(rt.presented("main-split-divider").is_some());

    rt.click("terminal-minimize");
    assert!(!rt.state.show_terminal);
    assert!(rt.find("terminal-pane").is_none());
    assert!(rt.find("main-split-divider").is_none());
    assert!(rt.presented("restore-terminal").is_some());

    rt.click("restore-terminal");
    assert!(rt.state.show_terminal);
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.presented("main-split-divider").is_some());
}

#[test]
fn terminal_fullscreen_hides_chrome_and_restores_panes() {
    let mut rt = test_runtime();

    rt.update(|s, tx| s.run_command("fullscreen", tx));
    rt.frame(1.0 / 60.0);

    assert!(rt.state.terminal_fullscreen);
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.find("project-rail").is_none());
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert!(rt.presented("restore-fullscreen").is_some());

    rt.click("restore-fullscreen");
    assert!(!rt.state.terminal_fullscreen);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("editor-pane").is_some());
}

#[test]
fn dragging_dividers_resizes_explorer_and_split_panes() {
    let mut rt = test_runtime();

    let (ex, ey) = rt.find("explorer-divider").unwrap();
    rt.pointer_down(ex, ey);
    rt.pointer_move(ex + 80.0, ey);
    rt.pointer_up(ex + 80.0, ey);
    rt.frame(1.0 / 60.0);
    assert!((rt.state.explorer_width - 304.0).abs() < 1.0);

    let (ex2, ey2) = rt.find("explorer-divider").unwrap();
    rt.pointer_down(ex2, ey2);
    rt.pointer_up(ex2, ey2);
    rt.pointer_down(ex2, ey2);
    rt.pointer_up(ex2, ey2);
    rt.frame(1.0 / 60.0);
    assert!((rt.state.explorer_width - 224.0).abs() < 0.1);

    let (sx, sy) = rt.find("main-split-divider").unwrap();
    let span = rt.state.main_panes_span[0];
    assert!(span > 200.0);
    rt.pointer_down(sx, sy);
    rt.pointer_move(sx + 100.0, sy);
    rt.pointer_up(sx + 100.0, sy);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.split_ratio > 0.55);

    let (sx2, sy2) = rt.find("main-split-divider").unwrap();
    rt.pointer_down(sx2, sy2);
    rt.pointer_up(sx2, sy2);
    rt.pointer_down(sx2, sy2);
    rt.pointer_up(sx2, sy2);
    rt.frame(1.0 / 60.0);
    assert!((rt.state.split_ratio - 0.50).abs() < 0.01);
}

#[test]
fn project_switch_commands_and_save_all_work() {
    let data_dir = temp_dir("multi-proj-data");
    let proj1 = temp_dir("multi-proj-1");
    let proj2 = temp_dir("multi-proj-2");
    fs::write(proj1.join("a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    fs::write(proj1.join("b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj1).unwrap();
    state.open_project_dir(&proj2).unwrap();

    let mut rt = test_runtime_with(state);
    assert_eq!(rt.state.workspace.active_index(), Some(1));

    rt.update(|s, tx| s.run_command("previous-project", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.workspace.active_index(), Some(0));

    rt.update(|s, _| {
        s.open_file("a.rs", false);
        s.open_file("b.rs", false);
    });
    rt.update(|s, _| {
        s.editor.tabs[0].dirty = true;
        if let selt_editor::model::EditorContent::Code { edit, .. } = &mut s.editor.tabs[0].content
        {
            edit.text = "pub fn a() -> i32 { 10 }\n".into();
        }
        s.editor.tabs[1].dirty = true;
        if let selt_editor::model::EditorContent::Code { edit, .. } = &mut s.editor.tabs[1].content
        {
            edit.text = "pub fn b() -> i32 { 20 }\n".into();
        }
    });
    rt.update(|s, tx| s.run_command("save-all", tx));
    assert!(!rt.state.editor.tabs[0].dirty);
    assert!(!rt.state.editor.tabs[1].dirty);
    assert_eq!(
        fs::read_to_string(proj1.join("a.rs")).unwrap(),
        "pub fn a() -> i32 { 10 }\n"
    );
    assert_eq!(
        fs::read_to_string(proj1.join("b.rs")).unwrap(),
        "pub fn b() -> i32 { 20 }\n"
    );

    rt.update(|s, tx| s.run_command("next-project", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.workspace.active_index(), Some(1));

    rt.update(|s, tx| s.run_command("project-1", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.workspace.active_index(), Some(0));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj1);
    let _ = fs::remove_dir_all(&proj2);
}

#[test]
fn open_project_explorer_edit_and_save_round_trip() {
    let data_dir = temp_dir("edit-data");
    let proj = temp_dir("edit-proj");
    fs::write(proj.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();

    let mut rt = test_runtime_with(state);
    rt.click("tree-file-lib.rs");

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

    rt.click("editor-save");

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

#[test]
fn terminal_layout_switch_and_find_bar_via_command_palette() {
    let data_dir = temp_dir("term-layout-data");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_workspace_scene();
    state.palette.open_with(PaletteMode::Commands, None);

    let mut rt = test_runtime_with(state);
    assert_eq!(rt.state.terminals.layout, TerminalLayout::Left);

    rt.update(|s, _| {
        s.palette.query.text = "terminal right".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-layout-terminal-right");
    assert_eq!(rt.state.terminals.layout, TerminalLayout::Right);

    rt.update(|s, _| {
        s.palette.open_with(PaletteMode::Commands, None);
        s.palette.query.text = "find in terminal".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-terminal-find");
    assert!(rt.state.terminals.find_open);
    assert!(rt.find("terminal-find-bar").is_some());

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn create_new_entry_respects_active_write_lease() {
    let data_dir = temp_dir("lease-data");
    let proj = temp_dir("lease-proj");

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();

    let lease = state.leases.acquire(&proj, "agent-term-1").unwrap();
    state.new_entry_kind = Some(NewEntryKind::File);
    state.new_entry_input.text = "blocked.rs".into();
    state.create_new_entry();

    assert!(!proj.join("blocked.rs").exists());
    assert!(
        state
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("write lease already held"))
    );

    assert!(state.leases.release(&lease));
    state.create_new_entry();
    assert!(proj.join("blocked.rs").exists());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn web_preview_scene_controls_viewport_inspect_errors_handoff_and_send() {
    let mut state = AppState::with_data_dir(temp_dir("preview-scene"));
    state.seed_preview_scene();
    let mut rt = test_runtime_with(state);

    assert!(rt.presented("web-preview-pane").is_some());
    assert!(rt.presented("preview-handoff-bar").is_some());
    assert!(rt.presented("preview-picked-bar").is_some());
    assert!(rt.presented("preview-canvas").is_some());

    rt.click("preview-viewport");
    assert_eq!(
        rt.state.previews.active_session().unwrap().state.viewport,
        selt_shared::web_preview::WebPreviewViewport::Tablet
    );

    rt.click("preview-inspect");
    assert!(!rt.state.previews.active_session().unwrap().state.inspect);

    rt.click("preview-errors-toggle");
    assert!(rt.state.preview_errors_open);
    assert!(rt.presented("preview-errors-drawer").is_some());

    rt.click("preview-send-errors");
    let err_draft = rt.state.last_preview_draft.as_deref().unwrap();
    assert!(err_draft.starts_with(selt_shared::web_preview::PREVIEW_ERRORS_HEADER));

    rt.click("preview-handoff-cancel");
    assert!(
        rt.state
            .previews
            .active_session()
            .unwrap()
            .state
            .handoff
            .is_none()
    );
}

#[test]
fn command_palette_opens_web_preview() {
    let mut state = AppState::with_data_dir(temp_dir("preview-cmd"));
    state.palette.open_with(PaletteMode::Commands, None);
    let mut rt = test_runtime_with(state);

    rt.update(|s, _| {
        s.palette.query.text = "open web preview".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-open-web-preview");
    assert!(rt.state.show_preview);
    assert!(rt.presented("web-preview-pane").is_some());
}

#[test]
fn preview_url_input_is_not_overwritten_by_polling() {
    let mut state = AppState::with_data_dir(temp_dir("preview-url-edit"));
    state.seed_preview_scene();
    let mut rt = test_runtime_with(state);

    rt.update(|s, _| {
        s.preview_url_input.text = "http://localhost:5173".into();
        s.poll_background();
    });
    rt.frame(1.0 / 60.0);

    assert_eq!(rt.state.preview_url_input.text, "http://localhost:5173");
}

#[test]
fn opening_file_while_preview_active_switches_back_to_editor() {
    let data_dir = temp_dir("preview-open-file-data");
    let proj = temp_dir("preview-open-file-proj");
    fs::write(proj.join("app.rs"), "fn main() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.show_preview = true;

    let mut rt = test_runtime_with(state);
    assert!(rt.presented("web-preview-pane").is_some());

    rt.click("tree-file-app.rs");
    assert!(!rt.state.show_preview);
    assert!(rt.state.show_editor);
    assert!(rt.presented("editor-pane").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}
