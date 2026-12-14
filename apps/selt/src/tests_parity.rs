//! Rune `Runtime` tests for Settings persistence and UI parity polish.

use std::fs;
use std::time::{Duration, Instant};

use rune::{Key, KeyEvent};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::ThemeId;

use crate::app::{ActivePane, AppState};
use crate::palette::{PaletteItem, PaletteMode};
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn settings_modal_tabs_persist_editor_terminal_agent_prefs_and_reset() {
    let data_dir = temp_dir("settings-persist");
    let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));
    rt.click("topbar-settings");
    assert!(rt.presented("settings-modal").is_some());

    // General: font family pill
    rt.click("settings-font-2");
    assert_eq!(rt.state.prefs.font_family, "SF Mono");
    assert_eq!(rt.state.editor.font_family, "SF Mono");
    assert_eq!(rt.state.terminals.font_family, "SF Mono");

    // Editor & Terminal tab
    rt.click("settings-tab-editor");
    rt.click("settings-editor-font-inc");
    rt.click("settings-terminal-font-inc");
    rt.click("settings-toggle-word-wrap");
    rt.click("settings-toggle-minimap");
    assert_eq!(rt.state.prefs.editor_font_size, 14);
    assert_eq!(rt.state.prefs.terminal_font_size, 14);
    assert!(rt.state.prefs.word_wrap);
    assert!(!rt.state.prefs.minimap);

    // Agent & Alerts tab
    rt.click("settings-tab-agent");
    rt.click("settings-perm-always");
    rt.click("settings-toggle-thinking");
    assert_eq!(
        rt.state.prefs.default_permissions,
        AgentPermissionMode::Always
    );
    assert!(!rt.state.prefs.show_thinking);

    // Shortcuts tab
    rt.click("settings-tab-shortcuts");
    assert!(rt.presented("settings-body").is_some());

    let loaded = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(loaded.font_family, "SF Mono");
    assert_eq!(loaded.editor_font_size, 14);
    assert_eq!(loaded.terminal_font_size, 14);
    assert!(loaded.word_wrap);
    assert!(!loaded.minimap);
    assert_eq!(loaded.default_permissions, AgentPermissionMode::Always);
    assert!(!loaded.show_thinking);

    // Reset Defaults restores and persists defaults cleanly
    rt.click("settings-reset-defaults");
    assert_eq!(rt.state.prefs.theme, ThemeId::Dark);
    assert_eq!(rt.state.prefs.editor_font_size, 13);
    assert_eq!(rt.state.prefs.terminal_font_size, 13);
    assert!(!rt.state.prefs.word_wrap);
    assert_eq!(rt.state.prefs.default_permissions, AgentPermissionMode::Ask);
    let after_reset = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(after_reset.editor_font_size, 13);
    assert_eq!(after_reset.default_permissions, AgentPermissionMode::Ask);

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn editor_and_terminal_tab_drag_reorder_and_double_click_pin() {
    let mut state = AppState::with_data_dir(temp_dir("tab-dnd"));
    state.seed_workspace_scene();
    state.show_explorer = false;
    state
        .editor
        .open_text("src/lib.rs", "pub fn lib() {}\n", false);
    state.editor.open_text("README.md", "# Readme\n", true);
    state
        .terminals
        .seed_demo_tab("term-2", b"second terminal\r\n");
    state.terminals.activate_tab(0);

    let mut rt = test_runtime_with(state);
    assert_eq!(rt.state.editor.tabs.len(), 3);
    assert!(rt.state.editor.tabs[2].is_preview);

    // Double-click preview tab to pin it
    let (ex, ey) = rt.find("editor-tab-2").unwrap();
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.pointer_down(ex, ey);
    rt.pointer_up(ex, ey);
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.editor.tabs[2].is_preview);

    // Drag editor tab 2 left -> reorders to index 1
    let (ex, ey) = rt.find("editor-tab-2").unwrap();
    rt.pointer_down(ex, ey);
    rt.pointer_move(ex - 96.0, ey);
    rt.pointer_up(ex - 96.0, ey);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.tabs[1].rel_path, "README.md");

    // Drag terminal tab 0 right -> swaps with tab 1
    let (tx, ty) = rt.find("terminal-tab-0").unwrap();
    rt.pointer_down(tx, ty);
    rt.pointer_move(tx + 96.0, ty);
    rt.pointer_up(tx + 96.0, ty);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.terminals.tabs[1].title, "Agent (core) · term-1");

    // Fullscreen button toggles terminal_fullscreen cleanly
    rt.click("terminal-fullscreen-btn");
    assert!(rt.state.terminal_fullscreen);
    assert!(rt.presented("restore-fullscreen").is_some());
}

#[test]
fn zoom_shortcuts_and_preview_restore_pill_work() {
    let data_dir = temp_dir("zoom-preview-restore");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    let mut rt = test_runtime_with(state);

    // Editor zoom
    rt.update(|s, tx| {
        s.active_pane = ActivePane::Editor;
        s.run_command("zoom-in", tx);
        s.run_command("zoom-in", tx);
    });
    assert_eq!(rt.state.prefs.editor_font_size, 15);
    assert_eq!(rt.state.editor.font_size, 15);
    rt.update(|s, tx| s.run_command("zoom-out", tx));
    assert_eq!(rt.state.prefs.editor_font_size, 14);
    rt.update(|s, tx| s.run_command("zoom-reset", tx));
    assert_eq!(rt.state.prefs.editor_font_size, 13);

    // Terminal zoom persists & updates prefs
    rt.update(|s, tx| {
        s.active_pane = ActivePane::Terminal;
        s.run_command("zoom-in", tx);
    });
    assert_eq!(rt.state.prefs.terminal_font_size, 14);
    assert_eq!(rt.state.terminals.font_size, 14);
    let saved = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(saved.terminal_font_size, 14);

    // Minimizing Web Preview exposes `restore-preview` pill which restores Preview
    rt.click("preview-minimize");
    assert!(!rt.state.show_preview);
    assert!(!rt.state.show_editor);
    assert!(rt.presented("restore-preview").is_some());
    rt.click("restore-preview");
    assert!(rt.state.show_preview);
    assert_eq!(rt.state.active_pane, ActivePane::Preview);

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn attention_toast_and_clickable_attention_item_jump_to_terminal() {
    let mut state = AppState::with_data_dir(temp_dir("attention-toast"));
    state.seed_workspace_scene();
    let second_id = state.terminals.seed_demo_tab("term-2", b"waiting\r\n");
    state.terminals.activate_tab(0);
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: second_id.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve write to Cargo.toml".to_string(),
        },
    });
    state.sync_attention_notifications();

    let mut rt = test_runtime_with(state);
    assert!(rt.presented("notification-toast").is_some());

    // Clicking toast jump focuses the blocked terminal and clears the toast
    rt.click("toast-jump");
    assert_eq!(rt.state.terminals.active, Some(1));
    assert!(rt.state.toast_notice.is_none());
    assert!(rt.find("notification-toast").is_none());

    // Attention popover items are also clickable to focus that terminal
    rt.update(|s, _| s.terminals.activate_tab(0));
    rt.click("topbar-attention-pill");
    assert!(rt.presented("attention-popover").is_some());
    rt.click("attention-item-0");
    assert_eq!(rt.state.terminals.active, Some(1));
    assert!(!rt.state.attention_open);
}

#[test]
fn omnibar_all_mode_keyboard_nav_tab_switch_and_project_switch() {
    let data_dir = temp_dir("omnibar-all-data");
    let proj1 = temp_dir("omnibar-proj-1");
    let proj2 = temp_dir("omnibar-proj-2");
    fs::write(proj1.join("main.rs"), "fn main() {}\n").unwrap();
    fs::write(proj1.join("main_helper.rs"), "pub fn help() {}\n").unwrap();
    fs::write(proj2.join("README.md"), "# Project Two\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj2).unwrap();
    state.open_project_dir(&proj1).unwrap();
    let mut rt = test_runtime_with(state);

    // Topbar omnibar opens unified All mode with projects and files indexed
    rt.click("topbar-omnibar");
    assert!(rt.state.palette.open);
    assert_eq!(rt.state.palette.mode, PaletteMode::All);
    assert!(rt.presented("palette-mode-all").is_some());

    // Typing filters files, commands (including descriptions), and projects
    rt.update(|s, _| {
        s.palette.query.text = "omnibar-proj-2".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("palette-project-0").is_some());

    // Keyboard navigation moves selection across items
    rt.update(|s, _| {
        s.palette.query.text = "main".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.palette.items().len() >= 2);
    assert_eq!(rt.state.palette.selected, 0);
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 1);
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 0);
    rt.key(KeyEvent::from(Key::End));
    rt.frame(1.0 / 60.0);
    let expected_last = rt.state.palette.items().len() - 1;
    assert_eq!(rt.state.palette.selected, expected_last);
    rt.key(KeyEvent::from(Key::Home));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 0);

    // Changing query preserves sticky selection while the item remains, and resets to 0 when it disappears
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 1);
    rt.update(|s, _| {
        s.palette.query.text = "helper".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 0);
    rt.update(|s, _| {
        s.palette.query.text = "main".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 1);
    rt.update(|s, _| {
        s.palette.query.text = "toggle".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 0);
    rt.update(|s, _| {
        s.palette.query.text = "main".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.palette.selected, 0);

    // Mode tabs preserve query text across switches
    rt.click("palette-mode-files");
    assert_eq!(rt.state.palette.mode, PaletteMode::QuickOpen);
    assert_eq!(rt.state.palette.query.text, "main");
    assert!(matches!(
        rt.state.palette.selected_item(),
        Some(PaletteItem::File(_))
    ));

    // Pressing Enter opens the selected file
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("main.rs")
    );

    // Clicking a project row switches the active project
    rt.click("topbar-omnibar");
    rt.update(|s, _| {
        s.palette.query.text = "omnibar-proj-2".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    rt.click("palette-project-0");
    assert_eq!(rt.state.workspace.active_index(), Some(0));

    // Escape closes the open Omnibar
    rt.click("topbar-omnibar");
    assert!(rt.state.palette.open);
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.palette.open);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj1);
    let _ = fs::remove_dir_all(&proj2);
}

#[test]
fn omnibar_content_search_regex_jumps_to_line_and_github_ref_detects() {
    let data_dir = temp_dir("omnibar-grep-data");
    let proj = temp_dir("omnibar-grep-proj");
    fs::write(
        proj.join("lib.rs"),
        "fn first() {}\nfn target_symbol_here() {}\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let mut rt = test_runtime_with(state);

    // Contents mode uses regex and jumps editor caret to matching line and column
    rt.click("topbar-omnibar");
    rt.click("palette-mode-grep");
    rt.update(|s, _| {
        s.palette.query.text = r"fn\s+target_\w+".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("palette-grep-0").is_some());
    rt.click("palette-grep-0");
    assert!(!rt.state.palette.open);
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("lib.rs")
    );
    // "fn first() {}\n" is 14 bytes -> line 2 col 1 sits at byte offset 14
    let ed = rt.state.editor.active_text_edit_mut().unwrap();
    assert_eq!((ed.anchor, ed.focus), (14, 14));

    // GitHub Issue/PR URL or owner/repo#123 surfaces intake row and resolves asynchronously
    rt.click("topbar-omnibar");
    rt.update(|s, _| {
        s.palette.query.text = "https://github.com/anomalyco/rune/issues/42".into();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("palette-github-0").is_some());
    rt.click("palette-github-0");
    assert!(!rt.state.palette.open);
    assert_eq!(
        rt.state.last_github_ref.as_deref(),
        Some("anomalyco/rune#42")
    );

    let start = Instant::now();
    while rt.state.github_intake_rx.is_some() && start.elapsed() < Duration::from_secs(5) {
        rt.update(|s, _| {
            s.poll_background();
        });
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(rt.state.github_intake_rx.is_none());
    let draft = rt.state.last_preview_draft.as_deref().unwrap();
    assert!(draft.contains("https://github.com/anomalyco/rune/issues/42"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn single_editor_and_terminal_tabs_stay_compact_instead_of_stretching() {
    let mut state = AppState::with_data_dir(temp_dir("compact-tabs"));
    state.seed_workspace_scene();
    let rt = test_runtime_with(state);

    let (ed_tab_rect, _) = rt.presented("editor-tab-0").unwrap();
    let (ed_pane_rect, _) = rt.presented("editor-pane").unwrap();
    assert!(
        ed_tab_rect[2] < 200.0 && ed_tab_rect[2] < ed_pane_rect[2] * 0.5,
        "single editor tab should stay compact, got width {} inside pane {}",
        ed_tab_rect[2],
        ed_pane_rect[2]
    );

    let (term_tab_rect, _) = rt.presented("terminal-tab-0").unwrap();
    let (term_pane_rect, _) = rt.presented("terminal-pane").unwrap();
    assert!(
        term_tab_rect[2] < 260.0 && term_tab_rect[2] < term_pane_rect[2] * 0.7,
        "single terminal tab should stay compact, got width {} inside pane {}",
        term_tab_rect[2],
        term_pane_rect[2]
    );
}
