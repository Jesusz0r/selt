//! Rune `Runtime` tests for Settings persistence and UI parity polish.

use std::fs;

use selt_runtime::workspace::WorkspaceManager;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::ThemeId;

use crate::app::AppState;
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
