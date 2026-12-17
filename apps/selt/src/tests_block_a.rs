use std::fs;

use rune::{Key, KeyEvent, Mods};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::app::AppState;
use crate::notifications::{collect_attention_entries, project_work_counts};
use crate::settings::SettingsTab;
use crate::shortcuts::effective_shortcut;
use crate::tests::{temp_dir, test_runtime_with};

fn key_event(key: Key, mods: Mods) -> KeyEvent {
    KeyEvent { key, mods }
}

#[test]
fn per_project_editor_tabs_isolate_and_unsaved_modal_guards_close() {
    let data_dir = temp_dir("blocka-tabs-data");
    let proj_a = temp_dir("blocka-proj-a");
    let proj_b = temp_dir("blocka-proj-b");
    fs::write(proj_a.join("a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(proj_b.join("b.rs"), "pub fn b() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    state.open_file("a.rs", false);
    state.open_project_dir(&proj_b).unwrap();
    state.open_file("b.rs", false);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Project B is active -> only b.rs is open.
    assert_eq!(rt.state.editor.tabs.len(), 1);
    assert_eq!(rt.state.editor.tabs[0].rel_path, "b.rs");

    // Switch to Project A -> only a.rs is open.
    rt.update(|s, _| s.select_project_index(0));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.tabs.len(), 1);
    assert_eq!(rt.state.editor.tabs[0].rel_path, "a.rs");

    // Switch to General workspace -> isolated empty editor.
    rt.click("project-general");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.workspace.active_index().is_none());
    assert!(rt.state.editor.tabs.is_empty());

    // Switch back to Project A, make a.rs dirty, attempt close -> unsaved modal appears.
    rt.update(|s, _| {
        s.select_project_index(0);
        if let Some(edit) = s.editor.active_text_edit_mut() {
            edit.text = "pub fn a() { /* edited */ }\n".into();
        }
        s.on_after_editor_edit();
        s.close_editor_tab(0);
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("unsaved-confirm-modal").is_some());
    assert_eq!(rt.state.editor.tabs.len(), 1);

    // Cancel keeps tab open.
    rt.click("unsaved-cancel-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("unsaved-confirm-modal").is_none());
    assert_eq!(rt.state.editor.tabs.len(), 1);

    // Save writes edited text to disk and closes tab.
    rt.update(|s, _| s.close_editor_tab(0));
    rt.frame(1.0 / 60.0);
    rt.click("unsaved-save-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("unsaved-confirm-modal").is_none());
    assert!(rt.state.editor.tabs.is_empty());
    assert!(
        fs::read_to_string(proj_a.join("a.rs"))
            .unwrap()
            .contains("/* edited */")
    );

    // Reopen, edit, Discard closes without writing to disk.
    rt.update(|s, _| {
        s.open_file("a.rs", false);
        if let Some(edit) = s.editor.active_text_edit_mut() {
            edit.text = "DISCARDED".into();
        }
        s.on_after_editor_edit();
        s.close_editor_tab(0);
    });
    rt.frame(1.0 / 60.0);
    rt.click("unsaved-discard-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.editor.tabs.is_empty());
    assert!(
        !fs::read_to_string(proj_a.join("a.rs"))
            .unwrap()
            .contains("DISCARDED")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn shortcut_recording_conflict_check_custom_dispatch_and_minimap_toggle() {
    let data_dir = temp_dir("blocka-sc-data");
    let proj = temp_dir("blocka-sc-proj");
    fs::write(
        proj.join("lib.rs"),
        "fn main() {\n    println!(\"hi\");\n}\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.open_file("lib.rs", false);
    state.prefs.minimap = true;
    state.apply_prefs_to_components();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("editor-minimap").is_some());

    // Toggle minimap off -> minimap disappears.
    rt.update(|s, _| s.update_prefs(|p| p.minimap = false));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("editor-minimap").is_none());

    // Open Settings -> Shortcuts, click new-file binding (top of File section) to record.
    rt.update(|s, _| {
        s.settings_open = true;
        s.settings_tab = SettingsTab::Shortcuts;
    });
    rt.frame(1.0 / 60.0);
    rt.click("shortcut-bind-new-file");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.shortcut_recorder.command.as_deref(),
        Some("new-file")
    );

    // Reject modifierless letter.
    let plain_x = key_event(Key::Text("x".into()), Mods::default());
    rt.update(|s, _| {
        assert!(crate::shortcuts::handle_shortcut_record_key(s, &plain_x));
    });
    assert!(
        rt.state
            .shortcut_recorder
            .feedback
            .as_deref()
            .unwrap_or("")
            .contains("modifier")
    );

    // Reject conflicting chord (CmdOrCtrl+O is used by Open folder).
    let primary_mod = if cfg!(target_os = "macos") {
        Mods {
            cmd: true,
            ..Default::default()
        }
    } else {
        Mods {
            ctrl: true,
            ..Default::default()
        }
    };
    let conflict_o = key_event(Key::Text("o".into()), primary_mod);
    rt.update(|s, _| {
        assert!(crate::shortcuts::handle_shortcut_record_key(s, &conflict_o));
    });
    assert!(
        rt.state
            .shortcut_recorder
            .feedback
            .as_deref()
            .unwrap_or("")
            .contains("already used")
    );

    // Record custom CmdOrCtrl+Alt+X.
    let custom_mod = Mods {
        alt: true,
        ..primary_mod
    };
    let custom_x = key_event(Key::Text("x".into()), custom_mod);
    rt.update(|s, _| {
        assert!(crate::shortcuts::handle_shortcut_record_key(s, &custom_x));
    });
    assert_eq!(
        effective_shortcut(&rt.state.prefs, "new-file"),
        "CmdOrCtrl+Alt+X"
    );

    // Restore defaults via button.
    rt.frame(1.0 / 60.0);
    rt.click("shortcut-restore-defaults");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        effective_shortcut(&rt.state.prefs, "new-file"),
        "CmdOrCtrl+Alt+N"
    );

    // Verify `auto_open_agent_files = false` prevents auto-opening new agent-edited files.
    fs::write(proj.join("agent_new.rs"), "pub const X: i32 = 1;\n").unwrap();
    rt.update(|s, _| {
        s.settings_open = false;
        s.update_prefs(|p| p.auto_open_agent_files = false);
        s.terminals.queue_edited_path(proj.join("agent_new.rs"));
        s.apply_agent_edited_paths();
    });
    assert!(
        !rt.state
            .editor
            .tabs
            .iter()
            .any(|t| t.rel_path == "agent_new.rs")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn project_rail_per_project_counts_reorder_and_corrupt_prefs_guard() {
    let data_dir = temp_dir("blocka-rail-data");
    let proj_a = temp_dir("blocka-rail-a");
    let proj_b = temp_dir("blocka-rail-b");
    fs::create_dir_all(&data_dir).unwrap();
    fs::write(data_dir.join("preferences.json"), "{corrupt").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    assert!(state.workspace.load_preferences_checked().is_err());
    state.prefs_load_error = Some("corrupt".into());
    state.settings_open = true;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-prefs-error").is_some());

    // Reset clears error and restores normal settings.
    rt.click("settings-prefs-reset");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.prefs_load_error.is_none());
    assert!(rt.find("settings-prefs-error").is_none());

    // Open two projects, create a blocked terminal in Project A, then switch to Project B.
    rt.update(|s, _| {
        s.settings_open = false;
        s.open_project_dir(&proj_a).unwrap();
        let tid_a = s.terminals.seed_demo_tab("agent-a", b"ready\r\n");
        s.terminals.activity.apply_sidecar_event(&SidecarEvent {
            terminal_id: tid_a.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentStart { run_id: None },
        });
        s.terminals.activity.apply_sidecar_event(&SidecarEvent {
            terminal_id: tid_a,
            generation: 1,
            kind: SidecarEventKind::PermissionRequest {
                reason: "Approve command".into(),
            },
        });
        s.open_project_dir(&proj_b).unwrap();
    });
    rt.frame(1.0 / 60.0);

    // Inactive Project A still reports 1 attention while Project B reports 0.
    let entries = collect_attention_entries(&rt.state);
    let key_a = rt.state.workspace.projects()[0].storage_key.clone();
    let key_b = rt.state.workspace.projects()[1].storage_key.clone();
    assert_eq!(project_work_counts(&rt.state, &key_a, &entries), (0, 1));
    assert_eq!(project_work_counts(&rt.state, &key_b, &entries), (0, 0));

    // General sits in its own separated section above folder projects, hides
    // empty counts, and folder projects stack working & attention vertically.
    let gen_rect = rt.presented("project-general").unwrap().0;
    let div_rect = rt.presented("project-general-divider").unwrap().0;
    let tabs_rect = rt.presented("project-tabs").unwrap().0;
    assert!(div_rect[1] >= gen_rect[1] + gen_rect[3] - 1.0);
    assert!(tabs_rect[1] >= div_rect[1]);
    assert!(rt.presented("project-general-counts").is_none());
    let work_rect = rt.presented("project-0-working").unwrap().0;
    let att_rect = rt.presented("project-0-attention").unwrap().0;
    assert!(
        att_rect[1] > work_rect[1],
        "working ({work_rect:?}) and attention ({att_rect:?}) must stack vertically"
    );

    // Reorder Project B up to index 0.
    rt.update(|s, _| s.move_active_project(-1));
    assert_eq!(rt.state.workspace.projects()[0].storage_key, key_b);
    assert_eq!(rt.state.workspace.projects()[1].storage_key, key_a);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn general_workspace_uses_canonical_key_and_window_focus_gates_notifications() {
    let data_dir = temp_dir("blocka-general-focus-data");
    let mut state = AppState::with_data_dir(data_dir.clone());
    assert_eq!(
        state.terminals.active_project_key,
        crate::unsaved::GENERAL_WORKSPACE_KEY
    );
    assert_eq!(
        crate::terminal_chooser::active_roster_key(&state),
        crate::unsaved::GENERAL_WORKSPACE_KEY
    );

    let tid = state.terminals.seed_demo_tab("general-agent", b"ready\r\n");
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart { run_id: None },
    });
    let entries = collect_attention_entries(&state);
    assert_eq!(
        project_work_counts(&state, crate::unsaved::GENERAL_WORKSPACE_KEY, &entries),
        (1, 0)
    );

    // Selecting General keeps the terminal visible and reports focused only when window_focused.
    state.select_general_workspace();
    assert_eq!(state.terminals.visible_tab_indices().len(), 1);
    assert!(state.is_terminal_focused(&tid));
    state.window_focused = false;
    assert!(!state.is_terminal_focused(&tid));

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn notifications_suppress_focused_terminal_and_auto_clear_on_focus() {
    let data_dir = temp_dir("blocka-notify-focus-data");
    let proj_dir = temp_dir("blocka-notify-focus-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid_1 = state.terminals.seed_demo_tab("agent-1", b"ready\r\n");
    let tid_2 = state.terminals.seed_demo_tab("agent-2", b"ready\r\n");
    state.terminals.activate_tab(0);

    // Focused active terminal (tid_1) must NOT raise toast_notice.
    assert!(state.is_terminal_focused(&tid_1));
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_1.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve bash".into(),
        },
    });
    state.sync_attention_and_notifications();
    assert!(state.toast_notice.is_none());

    // Background terminal (tid_2) DOES raise toast_notice.
    assert!(!state.is_terminal_focused(&tid_2));
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_2.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve edit".into(),
        },
    });
    state.sync_attention_and_notifications();
    assert_eq!(
        state.toast_notice.as_ref().map(|t| t.terminal_id.as_str()),
        Some(tid_2.as_str())
    );

    // Focusing tid_2 auto-clears the toast.
    state.terminals.activate_tab(1);
    state.sync_attention_and_notifications();
    assert!(state.toast_notice.is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn agent_settings_sidecar_remembers_recent_model_and_default_effort() {
    let data_dir = temp_dir("agent-settings-reuse");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let ev = SidecarEvent {
        terminal_id: "term-1".into(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("openai-codex/gpt-6.3-astra".into()),
            thinking_level: Some("high".into()),
            usage: None,
        },
    };
    state.handle_sidecar_workflow_event(&ev);
    assert_eq!(state.prefs.recent_models.len(), 1);
    assert_eq!(state.prefs.recent_models[0].provider, "openai-codex");
    assert_eq!(state.prefs.recent_models[0].model, "gpt-6.3-astra");
    assert_eq!(state.prefs.default_effort.as_deref(), Some("high"));

    let reloaded = state.workspace.load_preferences();
    assert_eq!(reloaded.recent_models[0].model, "gpt-6.3-astra");
    assert_eq!(reloaded.default_effort.as_deref(), Some("high"));
    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn preview_and_files_panels_isolate_per_project_and_project_switch_focuses_terminal() {
    let data_dir = temp_dir("proj-iso-focus-data");
    let proj_a = temp_dir("proj-iso-focus-a");
    let proj_b = temp_dir("proj-iso-focus-b");
    fs::create_dir_all(proj_a.join("src")).unwrap();
    fs::write(proj_a.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::create_dir_all(proj_b.join("lib")).unwrap();
    fs::write(proj_b.join("lib/b.rs"), "pub fn b() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_project_key();
    state.terminals.seed_demo_tab("agent-a", b"> ");
    state.show_explorer = true;
    state.expanded_dirs.insert("src".into());
    state.explorer_filter.text = "a.rs".into();
    state.refresh_tree();
    state
        .previews
        .seed_demo_preview(&key_a, "http://localhost:3001", "App A");
    state.show_preview = true;
    let _ = state.sync_preview_pixels();

    // Opening Project B starts with isolated Files & Preview panels (hidden + no leaked tabs/filter).
    state.open_project_dir(&proj_b).unwrap();
    state.terminals.seed_demo_tab("agent-b", b"> ");
    assert!(!state.show_explorer);
    assert!(!state.show_preview);
    assert!(state.explorer_filter.text.is_empty());
    assert!(state.expanded_dirs.is_empty());
    assert!(state.previews.visible_session_indices().is_empty());
    assert!(state.previews.active_session().is_none());

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("files-panel").is_none());
    assert!(rt.find("web-preview-pane").is_none());

    // Clicking Project A in the rail restores A's Files + Preview state AND focuses terminal-viewport.
    rt.click("project-tab-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.show_explorer);
    assert!(rt.state.show_preview);
    assert_eq!(rt.state.explorer_filter.text, "a.rs");
    assert!(rt.state.expanded_dirs.contains("src"));
    assert_eq!(rt.state.previews.visible_session_indices().len(), 1);
    assert_eq!(
        rt.state
            .previews
            .active_session()
            .map(|s| s.state.url.as_str()),
        Some("http://localhost:3001")
    );
    assert!(rt.presented("files-panel").is_some());
    assert!(rt.presented("web-preview-pane").is_some());
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    // Clicking Project B switches back to B's clean isolated panels AND keeps focus on terminal-viewport.
    rt.click("project-tab-1");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_explorer);
    assert!(!rt.state.show_preview);
    assert!(rt.state.previews.visible_session_indices().is_empty());
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    // Clicking General hides Files & Preview cleanly.
    rt.click("project-general");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_explorer);
    assert!(!rt.state.show_preview);
    assert!(rt.state.previews.visible_session_indices().is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn agent_preview_close_hides_preview_panel_when_last_tab_closes() {
    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("agent-preview-close");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    assert!(state.show_preview);
    let pid = state
        .previews
        .active_session()
        .unwrap()
        .state
        .preview_id
        .clone();

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "preview",
            "action": "close",
            "previewId": pid,
        }),
        reply_tx: tx,
    });

    let resp = rx.recv().unwrap();
    assert!(resp.ok, "close command must succeed: {:?}", resp.error);
    assert!(
        !state.show_preview,
        "closing the last visible preview via agent must hide the preview pane"
    );
    assert!(state.previews.visible_session_indices().is_empty());

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn new_terminal_from_chooser_and_unfocused_typing_focus_terminal_viewport() {
    let data_dir = temp_dir("term-focus-chooser");
    let proj = temp_dir("term-focus-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let mut rt = test_runtime_with(state);
    rt.on_key = Some(crate::handle_global_key);
    rt.frame(1.0 / 60.0);

    // Empty project shows placeholder; clicking "New Shell" spawns a tab and focuses terminal-viewport.
    assert!(rt.presented("terminal-empty").is_some());
    rt.click("terminal-empty-shell");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("terminal-viewport").is_some());
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    // Even if focus is cleared (e.g. after returning from an OS dialog), typing routes to the
    // terminal and restores focus to terminal-viewport without needing a click.
    rt.update(|_, tx| tx.blur());
    rt.frame(1.0 / 60.0);
    assert_ne!(rt.presented_focus_key(), Some("terminal-viewport"));
    rt.key(KeyEvent {
        key: Key::Text("a".into()),
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn background_agent_edits_previews_and_panels_stay_isolated_per_project() {
    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("bg-iso-data");
    let proj_a = temp_dir("bg-iso-a");
    let proj_b = temp_dir("bg-iso-b");
    fs::write(proj_a.join("README.md"), "alpha\n").unwrap();
    fs::write(proj_b.join("README.md"), "beta\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_project_key();
    let term_a = state.terminals.seed_demo_tab("Agent A", b"a");
    // Open Checks pane & seed a preview belonging to project A.
    state.checks_ui.open = true;
    state
        .previews
        .seed_demo_preview(&key_a, "http://localhost:3001", "App A");

    // Switch to project B: Checks pane and project A's preview must NOT bleed into B.
    state.open_project_dir(&proj_b).unwrap();
    let key_b = state.active_project_key();
    assert_ne!(key_a, key_b);
    let _term_b = state.terminals.seed_demo_tab("Agent B", b"b");
    assert!(!state.checks_ui.open);
    assert!(!state.show_preview);
    assert!(!state.show_editor);
    assert!(state.previews.visible_session_indices().is_empty());

    // Background agent in project A edits relative `README.md`: must open in A's editor, NOT B's.
    state
        .terminals
        .queue_edited_path_for(term_a, std::path::PathBuf::from("README.md"));
    state.apply_agent_edited_paths();
    assert!(
        !state.show_editor && state.editor.tabs.is_empty(),
        "background agent edit in project A must not open project B's README.md"
    );

    // Background agent in project A issues a preview command with projectId=key_a:
    // must NOT flip show_preview on project B or hijack previews.active_project_key.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "preview",
            "action": "status",
            "projectId": key_a,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(
        resp.ok,
        "scoped preview status must succeed: {:?}",
        resp.error
    );
    assert!(
        !state.show_preview,
        "background project A preview activity must not show preview on project B"
    );
    assert_eq!(state.previews.active_project_key(), key_b);
    assert!(state.previews.visible_session_indices().is_empty());

    // Switching back to project A reveals its own auto-opened README.md, Checks panel, and preview.
    state.select_project_index(0);
    assert!(state.checks_ui.open);
    assert!(state.show_preview);
    assert!(state.show_editor);
    assert_eq!(state.editor.tabs.len(), 1);
    assert_eq!(state.editor.tabs[0].rel_path, "README.md");
    assert_eq!(state.previews.visible_session_indices().len(), 1);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}
