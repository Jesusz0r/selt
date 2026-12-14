//! Rune `Runtime` tests for Settings persistence and UI parity polish.

use std::fs;

use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::ThemeId;

use crate::app::{ActivePane, AppState};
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
