//! Rune `Runtime` headless integration tests for the Selt desktop shell.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use rune::{Env, Key, KeyEvent, Mods, Runtime};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::preferences::ThemeId;
use selt_terminal::state::TerminalLayout;

use super::{handle_global_key, view};
use crate::app::{ActivePane, AppState, RightPane};
use crate::explorer::NewEntryKind;
use crate::palette::PaletteMode;

static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

pub(crate) fn temp_dir(prefix: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "selt-ui-{prefix}-{}-{}",
        std::process::id(),
        TEST_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(&dir).unwrap()
}

pub(crate) fn test_runtime_with(state: AppState) -> Runtime<AppState> {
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

fn test_runtime_all_panes() -> Runtime<AppState> {
    let data_dir = temp_dir("state-all");
    let mut state = AppState::with_data_dir(data_dir);
    state.show_explorer = true;
    state.right_pane = RightPane::Editor;
    test_runtime_with(state)
}

fn right_click(rt: &mut Runtime<AppState>, key: &str) {
    let (x, y) = rt.find(key).unwrap();
    rt.pointer_move(x, y);
    rt.secondary_down(x, y);
    rt.secondary_up(x, y);
    rt.frame(1.0 / 60.0);
}

#[test]
fn default_layout_renders_projects_and_terminal_only() {
    let rt = test_runtime();
    assert!(rt.presented("topbar").is_some());
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.presented("status-bar").is_some());
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("explorer-divider").is_none());
    assert!(rt.find("editor-pane").is_none());
    assert!(rt.find("main-split-divider").is_none());
    assert!(rt.find("restore-explorer").is_none());
    assert!(rt.find("restore-editor").is_none());
}

#[test]
fn clicking_theme_pill_switches_active_theme() {
    let data_dir = temp_dir("theme-pref");
    let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));
    rt.update(|s, tx| s.run_command("open-settings", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-modal").is_some());
    rt.click("theme-light");
    assert_eq!(rt.state.prefs.theme, ThemeId::Light);
    let saved = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(saved.theme, ThemeId::Light);
    let _ = fs::remove_dir_all(&data_dir);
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
    assert!(!rt.state.show_explorer);
    rt.click("toggle-explorer");
    assert!(rt.state.show_explorer);
    assert!(rt.presented("files-panel").is_some());

    rt.click("toggle-explorer");
    assert!(!rt.state.show_explorer);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("explorer-divider").is_none());

    rt.click("toggle-explorer");
    assert!(rt.state.show_explorer);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("explorer-divider").is_some());
}

#[test]
fn minimize_and_restore_editor_and_terminal_panes() {
    let mut rt = test_runtime_all_panes();

    rt.click("editor-minimize");
    assert_ne!(rt.state.right_pane, RightPane::Editor);
    assert!(rt.find("editor-pane").is_none());
    assert!(rt.find("main-split-divider").is_none());
    assert!(rt.find("restore-editor").is_none());

    rt.click("right-rail-editor");
    assert_eq!(rt.state.right_pane, RightPane::Editor);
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
fn right_rail_switches_modes_and_topbar_omits_pane_toggles() {
    let mut rt = test_runtime();
    assert!(rt.find("topbar-settings").is_none());
    assert!(rt.find("topbar-toggle-editor").is_none());
    assert!(rt.find("topbar-toggle-preview").is_none());
    assert!(rt.find("topbar-toggle-schedules").is_none());

    for key in [
        "right-rail",
        "right-rail-editor",
        "right-rail-preview",
        "right-rail-shell",
        "right-rail-plan-board",
        "right-rail-review",
        "right-rail-checks",
        "right-rail-worldlines",
        "right-rail-schedules",
    ] {
        assert!(rt.presented(key).is_some(), "missing {key}");
    }

    rt.click("right-rail-plan-board");
    assert_eq!(rt.state.right_pane, RightPane::PlanBoard);
    rt.click("right-rail-review");
    assert_eq!(rt.state.right_pane, RightPane::Review);
    rt.click("right-rail-review");
    assert_eq!(rt.state.right_pane, RightPane::None);
}

#[test]
fn preview_expand_hides_agent_panel_and_restores_on_toggle_or_pane_switch() {
    let mut rt = test_runtime_all_panes();
    let initial_agent_tabs = rt.state.terminals.tabs.len();

    rt.click("right-rail-preview");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Preview);
    assert!(rt.state.show_terminal);
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.presented("web-preview-pane").is_some());

    rt.click("preview-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_terminal);
    assert!(rt.state.right_pane_expanded_hid_terminal);
    assert!(rt.find("terminal-pane").is_none());
    assert!(rt.presented("web-preview-pane").is_some());
    assert_eq!(rt.state.terminals.tabs.len(), initial_agent_tabs);

    rt.click("preview-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.show_terminal);
    assert!(!rt.state.right_pane_expanded_hid_terminal);
    assert!(rt.presented("terminal-pane").is_some());

    rt.click("preview-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_terminal);
    rt.click("right-rail-editor");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    assert!(rt.state.show_terminal);
    assert!(!rt.state.right_pane_expanded_hid_terminal);
}

#[test]
fn editor_and_terminal_expand_buttons_maximize_and_restore_panes() {
    let mut rt = test_runtime_all_panes();

    // 1. Editor expand button hides Agents panel and restores on second click or pane switch.
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    assert!(rt.state.show_terminal);
    assert!(rt.presented("editor-expand-toggle").is_some());

    rt.click("editor-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_terminal);
    assert!(rt.state.right_pane_expanded_hid_terminal);
    assert_eq!(rt.state.active_pane, ActivePane::Editor);
    assert!(rt.find("terminal-pane").is_none());
    assert!(rt.presented("editor-pane").is_some());
    assert!(rt.presented("restore-terminal").is_some());

    rt.click("editor-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.show_terminal);
    assert!(!rt.state.right_pane_expanded_hid_terminal);
    assert!(rt.presented("terminal-pane").is_some());

    // Switching away from expanded Editor restores the Agents panel.
    rt.click("editor-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_terminal);
    rt.click("right-rail-review");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Review);
    assert!(rt.state.show_terminal);
    assert!(!rt.state.right_pane_expanded_hid_terminal);

    // 2. Right-hand Shell terminal expand button hides Agents panel and restores on second click.
    rt.update(|s, _| s.set_right_pane(RightPane::Shell));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("shell-terminal-expand-toggle").is_some());

    rt.click("shell-terminal-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_terminal);
    assert!(rt.state.right_pane_expanded_hid_terminal);
    assert_eq!(rt.state.active_pane, ActivePane::Shell);
    assert!(rt.find("terminal-pane").is_none());
    assert!(rt.presented("shell-terminal-pane").is_some());

    rt.click("shell-terminal-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.show_terminal);
    assert!(!rt.state.right_pane_expanded_hid_terminal);
    assert!(rt.presented("terminal-pane").is_some());

    // 3. Left-hand Agents terminal maximize button toggles fullscreen and restores panes.
    assert!(rt.presented("terminal-expand-toggle").is_some());
    rt.click("terminal-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminal_fullscreen);
    assert!(rt.presented("terminal-pane").is_some());
    assert!(rt.find("project-rail").is_none());
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("shell-terminal-pane").is_none());
    assert!(rt.presented("restore-fullscreen").is_some());

    rt.click("terminal-expand-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_fullscreen);
    assert!(rt.presented("project-rail").is_some());
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("shell-terminal-pane").is_some());
}

#[test]
fn terminal_fullscreen_hides_chrome_and_restores_panes() {
    let mut rt = test_runtime_all_panes();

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
    let mut rt = test_runtime_all_panes();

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
    state.show_explorer = true;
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
    state.show_explorer = true;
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
    state
        .palette
        .open_with(PaletteMode::Commands, None, Vec::new());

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
    state
        .palette
        .open_with(PaletteMode::Commands, None, Vec::new());

    let mut rt = test_runtime_with(state);
    assert_eq!(rt.state.terminals.layout, TerminalLayout::Left);

    rt.update(|s, _| {
        s.palette.query.text = "terminal right".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-layout-terminal-right");
    assert_eq!(rt.state.terminals.layout, TerminalLayout::Right);

    rt.update(|s, _| {
        s.palette.open_with(PaletteMode::Commands, None, Vec::new());
        s.palette.query.text = "find in terminal".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-terminal-find");
    assert!(rt.state.terminals.find.open);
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
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("write lease already held"))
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
    state
        .palette
        .open_with(PaletteMode::Commands, None, Vec::new());
    let mut rt = test_runtime_with(state);

    rt.update(|s, _| {
        s.palette.query.text = "open web preview".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-cmd-open-web-preview");
    assert_eq!(rt.state.right_pane, RightPane::Preview);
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
    state.show_explorer = true;
    state.open_project_dir(&proj).unwrap();
    state.right_pane = RightPane::Preview;

    let mut rt = test_runtime_with(state);
    assert!(rt.presented("web-preview-pane").is_some());

    rt.click("tree-file-app.rs");
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    assert!(rt.presented("editor-pane").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn terminal_context_menu_select_all_clear_and_escape_dismiss() {
    let mut state = AppState::with_data_dir(temp_dir("term-ctx"));
    state.seed_workspace_scene();
    let mut rt = test_runtime_with(state);

    let (rect, _) = rt.presented("terminal-viewport").unwrap();
    let (tx, ty) = (rect[0] + 13.0, rect[1] + 20.0);
    // Drag from column 0 left-half across the top rows to select text regardless of reflow width;
    // a plain click clears selection.
    rt.pointer_down(tx, ty);
    rt.pointer_move(tx + 120.0, ty + 24.0);
    rt.pointer_up(tx + 120.0, ty + 24.0);
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state.terminals.selected_text().is_some(),
        "expected terminal selection after drag: rect={rect:?} start=({tx},{ty}) active_pane={:?} cell_metrics={:?} tab={:?}",
        rt.state.active_pane,
        rt.state.terminals.cell_metrics(),
        rt.state.terminals.active_tab().map(|t| (
            t.id.as_str(),
            t.cols,
            t.rows,
            t.emulator.has_selection(),
            t.emulator.display_offset()
        ))
    );

    rt.pointer_down(tx, ty);
    rt.pointer_up(tx, ty);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.selected_text().is_none());

    rt.secondary_down(tx, ty);
    rt.secondary_up(tx, ty);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("context-menu").is_some());

    // Item 2 = "Select All"
    rt.click("context-menu-item-2");
    assert!(rt.state.context_menu.is_none());
    let sel = rt.state.terminals.selected_text().unwrap();
    assert!(sel.contains("selt-terminal"));

    // Escape dismisses open context menu without clearing panes
    rt.secondary_down(tx, ty);
    rt.secondary_up(tx, ty);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("context-menu").is_some());
    rt.update(|s, tx| {
        assert!(handle_global_key(s, &KeyEvent::from(Key::Escape), tx));
    });
    rt.frame(0.1);
    assert!(rt.state.context_menu.is_none());
    assert!(rt.find("context-menu").is_none());
}

#[test]
fn editor_find_tab_context_menu_and_edit_commands() {
    let data_dir = temp_dir("editor-ctx-data");
    let proj = temp_dir("editor-ctx-proj");
    fs::write(proj.join("a.rs"), "fn alpha() {}\nfn alpha_two() {}\n").unwrap();
    fs::write(proj.join("b.rs"), "fn beta() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.open_file("b.rs", false);
    state.open_file("a.rs", true);
    let mut rt = test_runtime_with(state);

    assert_eq!(rt.state.editor.tabs.len(), 2);
    assert!(rt.state.editor.tabs[1].is_preview);

    // Pin preview tab via tab context menu (item 0 = "Pin Tab")
    let (tbx, tby) = rt.find("editor-tab-1").unwrap();
    rt.secondary_down(tbx, tby);
    rt.secondary_up(tbx, tby);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("context-menu").is_some());
    rt.click("context-menu-item-0");
    assert!(!rt.state.editor.tabs[1].is_preview);

    // Close Others via tab context menu on pinned a.rs (item 1 = "Close Others")
    let (tbx, tby) = rt.find("editor-tab-1").unwrap();
    rt.secondary_down(tbx, tby);
    rt.secondary_up(tbx, tby);
    rt.frame(1.0 / 60.0);
    rt.click("context-menu-item-1");
    assert_eq!(rt.state.editor.tabs.len(), 1);
    assert_eq!(rt.state.editor.tabs[0].rel_path, "a.rs");

    // Cmd+F on Editor opens editor find bar and selects matches
    rt.update(|s, tx| {
        s.active_pane = ActivePane::Editor;
        let mut cmd_f = KeyEvent::from(Key::Command('f'));
        cmd_f.mods = Mods {
            cmd: true,
            ..Default::default()
        };
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.editor.find_open);
    assert!(rt.presented("editor-find-bar").is_some());

    rt.update(|s, _| {
        s.editor.find_input.text = "alpha".into();
        s.editor.refresh_find_matches();
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.find_matches.len(), 2);
    rt.click("editor-find-next");
    assert_eq!(rt.state.editor.find_index, Some(1));

    // Edit commands select-all / cut / undo mutate active editor text safely
    rt.update(|s, tx| {
        s.editor.close_find();
        s.run_command("select-all", tx);
        s.run_command("cut", tx);
    });
    assert!(
        rt.state
            .editor
            .active_text_edit_mut()
            .unwrap()
            .text
            .is_empty()
    );
    rt.update(|s, tx| s.run_command("undo", tx));
    assert!(
        rt.state
            .editor
            .active_text_edit_mut()
            .unwrap()
            .text
            .contains("alpha_two")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn cmd_f_routes_to_active_pane_without_stealing_focus_to_agents() {
    use selt_editor::model::EditorContent;

    let data_dir = temp_dir("cmd-f-routing-data");
    let proj = temp_dir("cmd-f-routing-proj");
    fs::write(proj.join("lib.rs"), "pub fn target() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_terminal = true;
    state.open_project_dir(&proj).unwrap();
    let proj_key = state.active_project_key();
    state.terminals.set_active_project(proj_key.clone());
    state.terminals.seed_demo_tab("Agent", b"ready\r\n");
    state.shells.set_active_project(proj_key);
    state.shells.seed_demo_tab("zsh", b"$ \r\n");
    state.open_file("lib.rs", false);
    let mut rt = test_runtime_with(state);

    let mut cmd_f = KeyEvent::from(Key::Command('f'));
    cmd_f.mods = Mods {
        cmd: true,
        ..Default::default()
    };

    // 1. Clicking inside CodeEditor focuses its TextEdit even if active_pane was still Terminal.
    //    Cmd+F must sync active_pane to Editor and open the editor find bar, never Agents.
    rt.update(|s, tx| {
        s.active_pane = ActivePane::Terminal;
        s.right_pane = RightPane::Editor;
        s.editor.active_text_edit_any_mut().unwrap().focused = true;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_pane, ActivePane::Editor);
    assert!(rt.state.editor.find_open);
    assert!(!rt.state.terminals.find.open);
    assert!(rt.presented("editor-find-bar").is_some());
    assert!(rt.find("terminal-find-bar").is_none());

    // 2. Editor Diff mode has no inline find bar: Cmd+F must stay a no-op without stealing to Agents.
    rt.update(|s, tx| {
        s.editor.close_find();
        if let EditorContent::Code {
            show_diff, edit, ..
        } = &mut s.editor.tabs[0].content
        {
            *show_diff = true;
            edit.focused = false;
        }
        s.active_pane = ActivePane::Editor;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.editor.find_open);
    assert!(!rt.state.terminals.find.open);

    // 3. Non-searchable right panes (Review, Checks with focused input, Preview) must not steal to Agents.
    rt.update(|s, tx| {
        s.set_right_pane(RightPane::Review);
        s.active_pane = ActivePane::Editor;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    assert!(!rt.state.terminals.find.open);

    rt.update(|s, tx| {
        s.set_right_pane(RightPane::Checks);
        s.active_pane = ActivePane::Terminal;
        s.checks_ui.custom_command.focused = true;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    assert_eq!(rt.state.active_pane, ActivePane::Editor);
    assert!(!rt.state.terminals.find.open);

    rt.update(|s, tx| {
        s.set_right_pane(RightPane::Preview);
        s.active_pane = ActivePane::Preview;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    assert!(!rt.state.terminals.find.open);

    // 4. Right-hand Shell pane opens its own shell find bar, not Agents.
    rt.update(|s, tx| {
        s.set_right_pane(RightPane::Shell);
        s.active_pane = ActivePane::Shell;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.shells.find.open);
    assert!(rt.find("shell-terminal-find-bar").is_some());
    assert!(!rt.state.terminals.find.open);
    assert!(!rt.state.editor.find_open);

    // 5. Agents pane active opens the Agents terminal find bar.
    rt.update(|s, tx| {
        s.shells.close_find();
        s.set_right_pane(RightPane::Editor);
        s.active_pane = ActivePane::Terminal;
        assert!(handle_global_key(s, &cmd_f, tx));
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminals.find.open);
    assert!(!rt.state.editor.find_open);
    assert!(rt.find("terminal-find-bar").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn preview_canvas_context_menu_and_focus_routing() {
    let mut state = AppState::with_data_dir(temp_dir("preview-ctx"));
    state.seed_preview_scene();
    let mut rt = test_runtime_with(state);

    let (cx, cy) = rt.find("preview-canvas").unwrap();
    rt.pointer_down(cx, cy);
    rt.pointer_up(cx, cy);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_pane, ActivePane::Preview);

    rt.secondary_down(cx, cy);
    rt.secondary_up(cx, cy);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("context-menu").is_some());
    assert!(rt.presented("context-menu-item-0").is_some());
    assert!(rt.presented("context-menu-item-8").is_some());
}

#[test]
fn explorer_context_menu_new_copy_paste_duplicate_rename_and_delete() {
    let data_dir = temp_dir("ex-ctx-data");
    let proj = temp_dir("ex-ctx-proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
    fs::write(proj.join("README.md"), "# Hello\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.show_explorer = true;
    state.open_project_dir(&proj).unwrap();
    let mut rt = test_runtime_with(state);

    // Right-click folder `src` -> New File… -> creates `src/util.rs`
    right_click(&mut rt, "tree-dir-src");
    assert!(rt.presented("context-menu").is_some());
    rt.click("context-menu-item-0");
    assert_eq!(rt.state.new_entry_input.text, "src/");
    rt.update(|s, _| s.new_entry_input.text = "src/util.rs".into());
    rt.click("explorer-new-create");
    assert!(proj.join("src/util.rs").is_file());
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("src/util.rs")
    );

    // Right-click `README.md` -> Duplicate (item 5) -> creates `README copy.md`
    right_click(&mut rt, "tree-file-README.md");
    rt.click("context-menu-item-5");
    assert!(proj.join("README copy.md").is_file());

    // Right-click `src/util.rs` -> Copy (item 3), then `src` -> Paste (item 4)
    right_click(&mut rt, "tree-file-src/util.rs");
    rt.click("context-menu-item-3");

    right_click(&mut rt, "tree-dir-src");
    rt.click("context-menu-item-4");
    assert!(proj.join("src/util copy.rs").is_file());

    // Open `src/util copy.rs` in editor, Mark as Mine (item 10), then Rename (item 6)
    rt.click("tree-file-src/util copy.rs");
    right_click(&mut rt, "tree-file-src/util copy.rs");
    rt.click("context-menu-item-10");
    assert!(
        rt.state
            .cached_tree
            .iter()
            .any(|n| n.rel_path == "src/util copy.rs" && n.is_mine)
    );

    right_click(&mut rt, "tree-file-src/util copy.rs");
    rt.click("context-menu-item-6");
    assert!(rt.presented("explorer-rename-box").is_some());
    rt.update(|s, _| s.rename_input.text = "helper.rs".into());
    rt.click("explorer-rename-confirm");
    assert!(!proj.join("src/util copy.rs").exists());
    assert!(proj.join("src/helper.rs").is_file());
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("src/helper.rs")
    );
    assert!(
        rt.state
            .cached_tree
            .iter()
            .any(|n| n.rel_path == "src/helper.rs" && n.is_mine)
    );

    // Cut `README copy.md` (item 2) and Paste (item 4) into `src` -> moves file and clears clipboard.
    right_click(&mut rt, "tree-file-README copy.md");
    rt.click("context-menu-item-2");
    assert!(rt.state.explorer_clipboard.as_ref().is_some_and(|c| c.cut));

    right_click(&mut rt, "tree-dir-src");
    rt.click("context-menu-item-4");
    assert!(!proj.join("README copy.md").exists());
    assert!(proj.join("src/README copy.md").is_file());
    assert!(rt.state.explorer_clipboard.is_none());

    // Hold a write lease by another writer -> delete must be blocked cleanly.
    rt.frame(0.1);
    let blocker = rt.state.leases.acquire(&proj, "term-1").unwrap();
    let (hx, hy) = rt.find("tree-file-src/helper.rs").unwrap();
    let (lx, ly) = rt.find("tree-file-src/lib.rs").unwrap();
    assert!(
        (hy - ly).abs() > 10.0,
        "expected distinct rows: helper=({hx},{hy}) lib=({lx},{ly})"
    );
    rt.pointer_move(hx, hy);
    rt.secondary_down(hx, hy);
    rt.secondary_up(hx, hy);
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .context_menu
            .as_ref()
            .map(|m| m.items[7].action.clone()),
        Some(crate::context_menu::ContextAction::ExplorerDelete {
            rel_path: "src/helper.rs".into(),
            is_dir: false
        }),
        "menu items at ({hx},{hy}) vs lib ({lx},{ly}): {:?}",
        rt.state.context_menu
    );
    rt.click("context-menu-item-7");
    assert!(rt.presented("explorer-delete-box").is_some());
    rt.click("explorer-delete-confirm");
    assert!(proj.join("src/helper.rs").is_file());
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("write lease"))
    );
    assert!(rt.state.leases.release(&blocker));

    // Release lease and confirm delete removes file & closes its tab.
    rt.click("explorer-delete-confirm");
    assert!(
        !proj.join("src/helper.rs").exists(),
        "toasts={:?}, pending={:?}",
        rt.state.stacked_toasts,
        rt.state.pending_delete
    );
    assert!(
        rt.state
            .editor
            .tabs
            .iter()
            .all(|t| t.rel_path != "src/helper.rs")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn close_project_does_not_reinsert_and_preview_expand_is_per_project() {
    let data_dir = temp_dir("batch2-data");
    let proj_a = temp_dir("batch2-proj-a");
    let proj_b = temp_dir("batch2-proj-b");
    fs::write(proj_a.join("shared.rs"), "fn a() {}\n").unwrap();
    fs::write(proj_b.join("shared.rs"), "fn b() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_editor_key();
    state.open_file("shared.rs", false);
    state.set_right_pane(RightPane::Preview);
    state.toggle_right_pane_expand();
    assert!(!state.show_terminal);
    assert!(state.right_pane_expanded_hid_terminal);

    // Switching to project B restores terminal visibility instead of leaking A's expanded Preview.
    state.open_project_dir(&proj_b).unwrap();
    let key_b = state.active_editor_key();
    assert!(state.show_terminal);
    assert!(!state.right_pane_expanded_hid_terminal);
    state.open_file("shared.rs", false);

    // Primary editor guard ignores writes targeting a different root (e.g. a Worldline candidate).
    state.sync_primary_editor_after_disk_write(&proj_a, "shared.rs", Some("fn clobbered() {}\n"));
    if let selt_editor::model::EditorContent::Code { edit, .. } =
        &state.editor.active_tab().unwrap().content
    {
        assert_eq!(edit.text, "fn b() {}\n");
    } else {
        panic!("expected code tab");
    }

    // Closing active project B must NOT re-insert it into project_editors or project_ui.
    let idx_b = state
        .workspace
        .projects()
        .iter()
        .position(|p| p.storage_key == key_b)
        .unwrap();
    state.close_project_confirmed(idx_b);
    assert!(!state.project_editors.contains_key(&key_b));
    assert!(!state.project_ui.contains_key(&key_b));

    // Switching back to A restores A's expanded Preview state cleanly.
    assert_eq!(state.active_editor_key(), key_a);
    assert_eq!(state.right_pane, RightPane::Preview);
    assert!(state.right_pane_expanded_hid_terminal);
    assert!(!state.show_terminal);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}
