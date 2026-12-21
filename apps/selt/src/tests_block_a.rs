use std::fs;

use rune::{Key, KeyEvent, Mods};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::app::{ActiveModal, AppState, RightPane};
use crate::notifications::{ToastTone, collect_attention_entries, project_work_counts};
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
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.find("editor-pane").is_none());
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
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.find("editor-pane").is_none());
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
fn closing_last_editor_tab_and_review_file_hides_secondary_panels() {
    use crate::app::ActivePane;
    use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

    let data_dir = temp_dir("auto-hide-secondary-data");
    let proj = temp_dir("auto-hide-secondary-proj");
    fs::write(proj.join("a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
    fs::write(proj.join("b.rs"), "pub fn b() -> i32 { 2 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let tid = state.terminals.spawn_shell(proj.clone()).unwrap();
    state.open_file("a.rs", false);
    state.open_file("b.rs", false);
    state.active_pane = ActivePane::Editor;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.tabs.len(), 2);
    assert_eq!(rt.state.right_pane, RightPane::Editor);

    // Closing one of two editor tabs keeps the Editor panel open.
    rt.click("editor-tab-close-1");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.tabs.len(), 1);
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    assert!(rt.presented("editor-pane").is_some());

    // Closing the last editor tab hides the Editor panel and returns focus to the terminal.
    rt.click("editor-tab-close-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.editor.tabs.is_empty());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert!(rt.find("editor-pane").is_none());

    // Closing the last non-code (Image) tab also hides the Editor panel.
    rt.update(|s, _| {
        s.editor.open_image("logo.png", Vec::new());
        s.set_right_pane(RightPane::Editor);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.editor.tabs.len(), 1);
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    rt.click("editor-tab-close-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.editor.tabs.is_empty());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(rt.find("editor-pane").is_none());

    // Deleting the last open file from the explorer also hides the Editor panel.
    rt.update(|s, tx| {
        s.open_file("b.rs", false);
        s.request_delete_entry("b.rs", false, tx);
        s.confirm_delete_entry();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.state.editor.tabs.is_empty());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(rt.find("editor-pane").is_none());

    // Change Review: accepting the last modified file auto-hides the Review panel.
    let record_edit = |s: &mut AppState, new_content: &str, run_id: &str| {
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::AgentStart {
                    run_id: Some(run_id.into()),
                },
            },
        );
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolStart {
                    name: "edit_file".into(),
                    path: Some("a.rs".into()),
                },
            },
        );
        fs::write(proj.join("a.rs"), new_content).unwrap();
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("a.rs".into()),
                },
            },
        );
    };

    rt.update(|s, _| {
        record_edit(s, "pub fn a() -> i32 { 2 }\n", "run-accept");
        s.open_review_for_active_terminal();
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Review);
    rt.click("review-accept");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert!(rt.find("review-pane").is_none());

    // Change Review: reverting keeps the panel open for the Undo banner until dismissed.
    rt.update(|s, _| {
        record_edit(s, "pub fn a() -> i32 { 3 }\n", "run-revert");
        s.open_review_for_active_terminal();
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Review);
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Review);
    assert!(rt.presented("review-undo-banner").is_some());

    rt.click("review-undo-dismiss");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert!(rt.find("review-pane").is_none());

    // Change Review: reverting a deleted file (no Undo banner) auto-hides the Review panel immediately.
    rt.update(|s, _| {
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::AgentStart {
                    run_id: Some("run-delete".into()),
                },
            },
        );
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolStart {
                    name: "delete_file".into(),
                    path: Some("a.rs".into()),
                },
            },
        );
        fs::remove_file(proj.join("a.rs")).unwrap();
        s.timeline.record_sidecar_event(
            Some(&proj),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "delete_file".into(),
                    ok: true,
                    path: Some("a.rs".into()),
                },
            },
        );
        s.open_review_for_active_terminal();
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Review);
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.review_ui.undo_revert.is_none());
    assert!(rt.find("review-undo-banner").is_none());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert!(rt.find("review-pane").is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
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
        s.set_active_modal(ActiveModal::Settings);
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
        s.close_settings_modal();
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
    state.load_preferences_on_startup(false);
    assert!(state.prefs_load_error.is_some());
    assert!(state.stacked_toasts.is_empty());
    state.load_preferences_on_startup(true);
    assert!(state.prefs_load_error.is_some());
    assert!(state.stacked_toasts.iter().any(|t| {
        t.tone == ToastTone::Error
            && t.message
                .contains("Preferences file could not be loaded (saves paused)")
    }));
    state.set_active_modal(ActiveModal::Settings);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-prefs-error").is_some());

    // Retry while still corrupt surfaces an error toast instead of failing silently.
    rt.state.stacked_toasts.clear();
    rt.click("settings-prefs-retry");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.prefs_load_error.is_some());
    assert!(rt.state.stacked_toasts.iter().any(|t| {
        t.tone == ToastTone::Error && t.message.contains("Preferences file could not be loaded")
    }));

    // Reset clears error and restores normal settings.
    rt.click("settings-prefs-reset");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.prefs_load_error.is_none());
    assert!(rt.find("settings-prefs-error").is_none());

    // Open two projects, create a blocked terminal in Project A, then switch to Project B.
    rt.update(|s, _| {
        s.close_settings_modal();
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

    // Focused active terminal (tid_1) must NOT raise a toast or play a sound.
    assert!(state.is_terminal_focused(&tid_1));
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_1.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve bash".into(),
        },
    });
    state.sync_attention_and_notifications();
    assert!(state.stacked_toasts.is_empty());
    assert!(state.dispatched_sounds.is_empty());

    // Background terminal (tid_2) DOES raise a bottom-right actionable toast.
    assert!(!state.is_terminal_focused(&tid_2));
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_2.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve edit".into(),
        },
    });
    state.sync_attention_and_notifications();
    assert_eq!(state.stacked_toasts.len(), 1);
    assert_eq!(
        state.stacked_toasts[0].action,
        Some(crate::notifications::ToastAction::Terminal(tid_2.clone()))
    );

    // Focusing tid_2 auto-clears the toast.
    state.terminals.activate_tab(1);
    state.sync_attention_and_notifications();
    assert!(state.stacked_toasts.is_empty());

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
            usage_totals: None,
            permissions: None,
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
    state.right_pane = RightPane::Preview;
    let _ = state.sync_preview_pixels();

    // Opening Project B starts with isolated Files & Preview panels (hidden + no leaked tabs/filter).
    state.open_project_dir(&proj_b).unwrap();
    state.terminals.seed_demo_tab("agent-b", b"> ");
    assert!(!state.show_explorer);
    assert_eq!(state.right_pane, RightPane::None);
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
    assert_eq!(rt.state.right_pane, RightPane::Preview);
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
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(rt.state.previews.visible_session_indices().is_empty());
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    // Clicking General hides Files & Preview cleanly.
    rt.click("project-general");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.show_explorer);
    assert_eq!(rt.state.right_pane, RightPane::None);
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
    state.preview_errors_open = true;
    state.active_pane = crate::app::ActivePane::Preview;
    assert_eq!(state.right_pane, RightPane::Preview);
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
    assert_ne!(
        state.right_pane,
        RightPane::Preview,
        "closing the last visible preview via agent must hide the preview pane"
    );
    assert!(!state.preview_errors_open);
    assert_eq!(state.active_pane, crate::app::ActivePane::Terminal);
    assert!(state.pending_focus_terminal);
    assert!(state.previews.visible_session_indices().is_empty());

    // Closing the last preview while a modal is open must hide the pane without stealing focus.
    state.seed_preview_scene();
    state.active_modal = crate::app::ActiveModal::Settings;
    state.pending_focus_terminal = false;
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
    assert_eq!(state.right_pane, RightPane::None);
    assert!(
        !state.pending_focus_terminal,
        "closing preview behind an open modal must not steal focus back to the terminal"
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn closing_last_preview_tab_from_ui_hides_preview_panel() {
    use crate::app::ActivePane;

    let data_dir = temp_dir("ui-preview-close");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    let project_key = state.active_project_key();
    // Seed a second preview on a different project to ensure hiding keys off visible tabs only.
    state.previews.seed_demo_preview(
        "other-project",
        "http://localhost:3001/other",
        "Other Project Preview",
    );
    state.previews.set_active_project(project_key);
    state.active_pane = ActivePane::Preview;
    state.preview_errors_open = true;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.previews.visible_session_indices().len(), 1);
    assert_eq!(rt.state.previews.sessions().len(), 2);
    assert_eq!(rt.state.right_pane, RightPane::Preview);
    assert!(rt.presented("preview-tab-close-0").is_some());

    // Closing the last visible tab hides the preview panel and returns focus to the terminal,
    // without closing the background project's preview tab.
    rt.click("preview-tab-close-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.previews.visible_session_indices().is_empty());
    assert_eq!(rt.state.previews.sessions().len(), 1);
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(rt.state.show_terminal);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert!(!rt.state.preview_errors_open);
    assert!(rt.find("preview-tab-close-0").is_none());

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

    // Empty project shows placeholder; clicking "Open shell" spawns a right-side terminal tab
    // and focuses shell-terminal-viewport.
    assert!(rt.presented("terminal-empty").is_some());
    rt.click("terminal-empty-shell");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("shell-terminal-viewport").is_some());
    assert_eq!(rt.presented_focus_key(), Some("shell-terminal-viewport"));

    // Even if focus is cleared (e.g. after returning from an OS dialog), typing routes to the
    // active shell terminal and restores focus to shell-terminal-viewport without needing a click.
    rt.update(|_, tx| tx.blur());
    rt.frame(1.0 / 60.0);
    assert_ne!(rt.presented_focus_key(), Some("shell-terminal-viewport"));
    rt.key(KeyEvent {
        key: Key::Text("a".into()),
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.presented_focus_key(), Some("shell-terminal-viewport"));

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
    state.right_pane = RightPane::Checks;
    state
        .previews
        .seed_demo_preview(&key_a, "http://localhost:3001", "App A");

    // Switch to project B: Checks pane and project A's preview must NOT bleed into B.
    state.open_project_dir(&proj_b).unwrap();
    let key_b = state.active_project_key();
    assert_ne!(key_a, key_b);
    let _term_b = state.terminals.seed_demo_tab("Agent B", b"b");
    assert_eq!(state.right_pane, RightPane::None);
    assert!(state.previews.visible_session_indices().is_empty());

    // Background agent in project A edits relative `README.md`: must open in A's editor, NOT B's.
    state
        .terminals
        .queue_edited_path_for(term_a, std::path::PathBuf::from("README.md"));
    state.apply_agent_edited_paths();
    assert!(
        state.right_pane == RightPane::None && state.editor.tabs.is_empty(),
        "background agent edit in project A must not open project B's README.md"
    );

    // Background agent in project A issues a preview command with projectId=key_a:
    // must NOT flip right_pane on project B or hijack previews.active_project_key.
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
    assert_ne!(
        state.right_pane,
        RightPane::Preview,
        "background project A preview activity must not show preview on project B"
    );
    assert_eq!(state.previews.active_project_key(), key_b);
    assert!(state.previews.visible_session_indices().is_empty());

    // Switching back to project A reveals its own auto-opened README.md; passive `preview status`
    // must NOT hijack project A's open Editor pane.
    state.select_project_index(0);
    assert_eq!(state.right_pane, RightPane::Editor);
    assert_eq!(state.editor.tabs.len(), 1);
    assert_eq!(state.editor.tabs[0].rel_path, "README.md");
    assert_eq!(state.previews.visible_session_indices().len(), 1);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn schedules_isolate_per_project_and_commit_backdrop_clears_draft_rx() {
    use std::sync::mpsc;

    let data_dir = temp_dir("iso-sched-data");
    let proj_a = temp_dir("iso-sched-a");
    let proj_b = temp_dir("iso-sched-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    state.open_schedules_panel();
    assert_eq!(state.right_pane, RightPane::Schedules);

    // Switching to project B isolates Schedules panel per project.
    state.open_project_dir(&proj_b).unwrap();
    assert_eq!(state.right_pane, RightPane::None);

    // Switching back to project A restores Schedules panel.
    state.select_project_index(0);
    assert_eq!(state.right_pane, RightPane::Schedules);

    // Commit modal backdrop close must clear `commit_draft_rx` and `loading`.
    let (_tx, rx) = mpsc::channel();
    state.set_active_modal(ActiveModal::Commit);
    state.commit_modal.loading = true;
    state.commit_draft_rx = Some(rx);
    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("commit-message-modal").is_some());
    rt.click("commit-modal-cancel");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, ActiveModal::None);
    assert!(rt.state.commit_draft_rx.is_none());
    assert!(!rt.state.commit_modal.loading);

    // Precise idle wake timers: toast expiry and draft debounce return bounded delays only when active.
    assert!(rt.state.next_toast_expiry_delay().is_none());
    rt.state.push_info_toast("saved");
    let toast_delay = rt.state.next_toast_expiry_delay().unwrap();
    assert!(toast_delay <= std::time::Duration::from_secs(5));

    assert!(rt.state.next_draft_flush_delay().is_none());
    let active_key = rt.state.active_project_key();
    rt.state
        .queue_draft_update(active_key, "README.md".into(), Some("draft content".into()));
    let draft_delay = rt.state.next_draft_flush_delay().unwrap();
    assert!(draft_delay <= std::time::Duration::from_millis(1500));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn virtualized_explorer_and_snapshot_viewer_render_bounded_windows() {
    use selt_runtime::workspace::TreeNode;

    let data_dir = temp_dir("virt-ui-data");
    let proj = temp_dir("virt-ui-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.show_explorer = true;
    state.explorer_viewport_h = 300.0;
    state.cached_tree = (0..2000)
        .map(|i| TreeNode {
            rel_path: format!("file_{i:04}.rs"),
            name: format!("file_{i:04}.rs"),
            is_dir: false,
            depth: 0,
            is_mine: false,
        })
        .collect();

    // Seed 10,000-line snapshot preview in Review pane.
    let big_content: String = (0..10_000).map(|i| format!("line {i}\n")).collect();
    state.right_pane = RightPane::Review;
    state.review_ui.snapshot_viewport_h = 380.0;
    state.review_ui.snapshot_view = Some(crate::timeline_bar::SnapshotPreview::new(
        "term-1".into(),
        1,
        Some("big.rs".into()),
        "dot".into(),
        big_content,
        None,
    ));

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Explorer virtualizes: top rows exist, row 1500 is NOT built on frame.
    assert!(rt.find("tree-file-file_0000.rs").is_some());
    assert!(rt.find("tree-file-file_1500.rs").is_none());

    // Snapshot virtualizes: line 0 exists, line 5000 is NOT built on frame.
    assert!(rt.find("snapshot-line-0").is_some());
    assert!(rt.find("snapshot-line-5000").is_none());

    // Scrolling explorer and snapshot brings deep rows into the virtualized window.
    rt.update(|s, _| {
        s.explorer_scroll_y = 1500.0 * 27.0;
        s.review_ui.snapshot_scroll_y = 5000.0 * 19.0;
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("tree-file-file_1500.rs").is_some());
    assert!(rt.find("tree-file-file_0000.rs").is_none());
    assert!(rt.find("snapshot-line-5000").is_some());
    assert!(rt.find("snapshot-line-0").is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn async_palette_files_shows_searching_and_caches_items_and_context_menu_shortcuts_are_platform_aware()
 {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    let data_dir = temp_dir("async-pal-data");
    let proj = temp_dir("async-pal-proj");
    fs::write(proj.join("alpha.rs"), "pub fn alpha() {}\n").unwrap();
    fs::write(proj.join("beta.rs"), "pub fn beta() {}\n").unwrap();

    let woke = Arc::new(AtomicBool::new(false));
    let woke_c = Arc::clone(&woke);
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.bg_wake = Some(Arc::new(move || {
        woke_c.store(true, Ordering::Release);
    }));
    state.palette.open_with_waker(
        crate::palette::PaletteMode::QuickOpen,
        Some(&proj),
        Vec::new(),
        state.bg_wake.clone(),
    );
    assert!(state.palette.bg_search.searching);

    let mut settled = false;
    for _ in 0..80 {
        if state.poll_background() {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(settled);
    assert!(woke.load(Ordering::Acquire));
    assert!(!state.palette.bg_search.searching);
    assert!(state.palette.items().iter().any(|i| matches!(
        i,
        crate::palette::PaletteItem::File(m) if m.rel_path == "alpha.rs"
    )));
    // Repeated calls with same query reuse cache cleanly.
    let count_first = state.palette.with_items(|items| items.len());
    let count_second = state.palette.with_items(|items| items.len());
    assert_eq!(count_first, count_second);

    // Platform-aware context menu shortcuts.
    let menu = crate::context_menu::editor_code_context_menu(true, false, false, 0.0, 0.0);
    let expected_undo = if cfg!(target_os = "macos") {
        "Cmd+Z"
    } else {
        "Ctrl+Z"
    };
    assert_eq!(menu.items[0].shortcut, Some(expected_undo));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn github_and_commit_modal_escape_clears_focus_so_terminal_typing_works_immediately() {
    use rune::{Key, KeyEvent};
    use selt_runtime::commit_message::{CommitDiffFile, CommitFileStatus};

    let data_dir = temp_dir("modal-esc-data");
    let proj = temp_dir("modal-esc-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.terminals.seed_demo_tab("agent", b"$ ");
    state.active_pane = crate::app::ActivePane::Terminal;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // 1. Open GitHub modal, focus its input, press Escape.
    rt.update(|s, tx| {
        s.open_github_modal(None, tx);
        s.github_modal.ref_input.focused = true;
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, crate::app::ActiveModal::Github);
    assert!(rt.state.has_focused_text_input());

    let esc = KeyEvent::from(Key::Escape);
    rt.key(esc.clone());
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, crate::app::ActiveModal::None);
    assert!(!rt.state.github_modal.ref_input.focused);
    assert!(
        !rt.state.has_focused_text_input(),
        "closing GitHub modal with Esc must unblock terminal typing immediately"
    );
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));

    // 2. Open Commit modal, focus its subject input, press Escape.
    rt.update(|s, _| {
        s.open_commit_modal_for_files(
            "test",
            vec![CommitDiffFile {
                rel_path: "src/lib.rs".into(),
                before: Some("a\n".into()),
                after: Some("b\n".into()),
                status: CommitFileStatus::Modified,
            }],
        );
        s.commit_modal.subject_input.focused = true;
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, crate::app::ActiveModal::Commit);
    assert!(rt.state.has_focused_text_input());

    rt.key(esc);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, crate::app::ActiveModal::None);
    assert!(!rt.state.commit_modal.subject_input.focused);
    assert!(
        !rt.state.has_focused_text_input(),
        "closing Commit modal with Esc must unblock terminal typing immediately"
    );

    // 3. Even if a hidden panel's input retains `.focused = true`, gating keeps terminal unblocked.
    rt.update(|s, _| {
        s.show_explorer = false;
        s.explorer_filter.focused = true;
        s.right_pane = RightPane::None;
        s.preview_url_input.focused = true;
        s.checks_ui.custom_command.focused = true;
        s.plan_board_ui.new_task_input.focused = true;
        s.worldlines_ui.challenge_input.focused = true;
        s.perm_rule_input.focused = true;
        s.editor.find_open = false;
        s.editor.find_input.focused = true;
    });
    assert!(
        !rt.state.has_focused_text_input(),
        "hidden inputs must never block terminal typing"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn bg_draft_writer_ordered_clear_prevents_draft_resurrection_on_reopen() {
    use std::sync::Arc;

    let data_dir = temp_dir("draft-order-data");
    let proj = temp_dir("draft-order-proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("note.txt"), "initial\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.bg_draft_writer = Some(crate::bg_ops::BgDraftWriter::spawn(
        data_dir.clone(),
        Arc::new(|| {}),
    ));
    state.open_project_dir(&proj).unwrap();
    state.open_file("note.txt", false);

    // Edit file, force-flush draft through FIFO writer, then save file (ordered Clear).
    state.editor.active_text_edit_mut().unwrap().text = "updated\n".into();
    state.on_after_editor_edit();
    let _ = state.flush_pending_drafts(false);
    // Explicitly queue a save and then save_active_file -> clear_draft_ordered.
    let key = state.active_project_key();
    state.save_draft_ordered(&key, "note.txt", "stale-draft");
    state.save_active_file();

    // Reopening project flushes bg_draft_writer before load_drafts; draft must NOT resurrect.
    state.close_project_confirmed(0);
    state.open_project_dir(&proj).unwrap();
    assert!(
        state.drafts.load_drafts(&key).is_empty(),
        "saved file draft must stay cleared after FIFO flush"
    );
    assert!(
        state.editor.tabs.is_empty(),
        "reopening project must not restore cleared draft tab"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn background_pdf_polls_parked_project_editor_and_pdf_view_focuses_editor() {
    use rune::{Key, KeyEvent};
    use selt_editor::model::EditorContent;
    use std::sync::Arc;
    use std::time::Duration;

    let data_dir = temp_dir("bg-pdf-proj-data");
    let proj_a = temp_dir("bg-pdf-proj-a");
    let proj_b = temp_dir("bg-pdf-proj-b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    fs::write(proj_a.join("doc.pdf"), b"not-a-real-pdf").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.bg_wake = Some(Arc::new(|| {}));
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_project_key();
    state.open_file("doc.pdf", false);

    // Immediately switch to Project B while Project A's PDF is decoding in background.
    state.open_project_dir(&proj_b).unwrap();

    // Poll background while Project B is active: Project A's parked editor must still settle!
    let mut settled = false;
    for _ in 0..80 {
        state.poll_background();
        if let Some(ed_a) = state.project_editors.get(&key_a)
            && let Some(tab) = ed_a.active_tab()
            && let EditorContent::Pdf { loading: false, .. } = &tab.content
        {
            settled = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        settled,
        "parked project editor PDF job must complete via AppState::poll_background()"
    );

    // Switch back to Project A and verify clicking editor-pdf-view sets ActivePane::Editor
    // and modified arrow chords are ignored by pdf_body.
    state.select_project_index(0);
    state.right_pane = RightPane::Editor;
    state.active_pane = crate::app::ActivePane::Terminal;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.find("editor-pdf-view").is_some());
    rt.click("editor-pdf-view");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Editor);

    // Modified chord (Cmd+Right) must not crash or be eaten by pdf_body.
    let mut cmd_right = KeyEvent::from(Key::Right);
    cmd_right.mods.cmd = true;
    rt.key(cmd_right);
    rt.frame(1.0 / 60.0);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn terminal_ime_and_focus_retention_across_fullscreen_explorer_and_bg_opens() {
    use rune::Ime;

    let data_dir = temp_dir("ime-retention-data");
    let proj = temp_dir("ime-retention-proj");
    fs::create_dir_all(&proj).unwrap();
    fs::write(proj.join("edited.rs"), "pub fn ok() {}\n").unwrap();
    fs::write(proj.join("cli.rs"), "pub fn cli() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.terminals.seed_demo_tab("agent", b"> ");
    state.show_explorer = true;
    state.show_terminal = false;
    state.terminal_fullscreen = true;
    state.active_pane = crate::app::ActivePane::Terminal;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // 1. Fullscreen terminal with show_terminal == false still accepts IME and focuses viewport.
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, tx| {
        s.active_pane = crate::app::ActivePane::Editor;
        s.focus_terminal_if_visible(tx);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.ime_area.is_some());

    // 2. toggle_terminal_fullscreen entering fullscreen restores ActivePane::Terminal.
    rt.update(|s, _| {
        s.terminal_fullscreen = false;
        s.show_terminal = false;
        s.active_pane = crate::app::ActivePane::Editor;
        s.toggle_terminal_fullscreen();
    });
    assert!(rt.state.terminal_fullscreen);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);

    // 3. Explorer prompts block IME only when Explorer is visible and not in terminal fullscreen.
    rt.update(|s, _| {
        s.show_explorer = true;
        s.terminal_fullscreen = false;
        s.show_terminal = true;
        s.new_entry_kind = Some(crate::explorer::NewEntryKind::File);
    });
    assert!(!crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.show_explorer = false;
    });
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.show_explorer = true;
        s.terminal_fullscreen = true;
    });
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.new_entry_kind = None;
        s.rename_target = Some(crate::explorer_ops::RenameTarget {
            rel_path: "edited.rs".into(),
            is_dir: false,
        });
        s.terminal_fullscreen = false;
        s.show_explorer = true;
    });
    assert!(!crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.show_explorer = false;
    });
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.rename_target = None;
        s.pending_delete = Some(crate::explorer_ops::DeleteTarget {
            rel_path: "edited.rs".into(),
            is_dir: false,
        });
        s.show_explorer = true;
    });
    assert!(!crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.show_explorer = false;
    });
    assert!(crate::hooks::terminal_accepts_ime(&rt.state));
    rt.update(|s, _| {
        s.pending_delete = None;
    });

    // 4. Agent auto-open and CLI open with noFocus=true do not steal active_pane or exit fullscreen.
    rt.update(|s, _| {
        s.prefs.auto_open_agent_files = true;
        s.terminal_fullscreen = true;
        s.active_pane = crate::app::ActivePane::Terminal;
        s.terminals.queue_edited_path(proj.join("edited.rs"));
        s.apply_agent_edited_paths();
    });
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.state.terminal_fullscreen);
    assert!(
        rt.state
            .editor
            .tabs
            .iter()
            .any(|t| t.rel_path == "edited.rs"),
        "agent edit must still open the file tab in background"
    );
    rt.update(|s, _| {
        s.open_file_with_focus("cli.rs", false, false);
    });
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.state.terminal_fullscreen);
    assert!(
        rt.state.editor.tabs.iter().any(|t| t.rel_path == "cli.rs"),
        "noFocus open must still open the file tab"
    );

    // 5. Focusing terminal-viewport restores ActivePane::Terminal and advertises ime_area.
    rt.update(|s, tx| {
        s.terminal_fullscreen = false;
        s.show_terminal = true;
        s.active_pane = crate::app::ActivePane::Editor;
        tx.focus("terminal-viewport", false);
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_pane, crate::app::ActivePane::Terminal);
    assert!(rt.ime_area.is_some());

    // 6. Mid-composition macOS Preedit("") -> Commit still passes through handle_ime even if
    // terminal_accepts_ime flips false after Preedit("´").
    rt.update(|s, tx| {
        assert!(crate::handle_ime(
            s,
            &Ime::Preedit("´".into(), Some((0, 2)), Vec::new()),
            tx
        ));
        s.active_pane = crate::app::ActivePane::Editor;
        assert!(!crate::hooks::terminal_accepts_ime(s));
        assert!(crate::handle_ime(
            s,
            &Ime::Preedit(String::new(), None, Vec::new()),
            tx
        ));
        assert!(s.terminals.has_active_ime_session());
        assert!(crate::handle_ime(s, &Ime::Commit("á".into()), tx));
        assert!(!s.terminals.has_active_ime_session());
    });

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn sound_alerts_dispatch_all_events_respect_focus_off_cooldown_and_persist_in_settings() {
    use selt_runtime::workspace::WorkspaceManager;
    use selt_shared::preferences::{AlertSound, SoundAlertsConfig, SoundEvent};
    use selt_shared::subagent_approval::SubagentApprovalRequest;

    let data_dir = temp_dir("sound-alerts-data");
    let proj = temp_dir("sound-alerts-proj");
    fs::create_dir_all(&proj).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    let tid = state.terminals.seed_demo_tab("agent-1", b"ready\r\n");
    state.terminals.activate_tab(0);
    state.window_focused = true;
    state.show_terminal = true;

    // 1. Quiet defaults: focused terminal suppresses both toast and sound.
    assert!(state.prefs.sound_alerts.only_when_unfocused);
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::PermissionRequest {
            reason: "Approve bash".into(),
        },
    });
    state.sync_attention_and_notifications();
    assert!(state.stacked_toasts.is_empty());
    assert!(state.dispatched_sounds.is_empty());

    // Enable all sounds and allow focused playback to exercise every event + cooldowns.
    state.prefs.sound_alerts = SoundAlertsConfig {
        enabled: true,
        only_when_unfocused: false,
        blocked: AlertSound::Ping,
        task_done: AlertSound::Glass,
        run_failed: AlertSound::Basso,
        verify_passed: AlertSound::Hero,
        verify_failed: AlertSound::Sosumi,
        scheduled: AlertSound::Pop,
        terminal_bell: AlertSound::Tink,
    };
    state.window_focused = false;
    state.seen_attention_keys.clear();
    state.sync_attention_and_notifications();
    assert_eq!(
        state.dispatched_sounds,
        vec![(SoundEvent::Blocked, AlertSound::Ping)]
    );

    // Global cooldown suppresses another distinct sound immediately afterwards.
    state.dispatch_sound_alert(SoundEvent::VerifyFailed);
    assert_eq!(state.dispatched_sounds.len(), 1);

    // Subagent approval shares Blocked event and is coalesced within cooldown.
    state
        .plan_board_ui
        .pending_approvals
        .push(SubagentApprovalRequest {
            request_id: "req-sound".into(),
            parent_terminal_id: tid.clone(),
            run_id: "bg-1".into(),
            command: "cargo check".into(),
            reason: "needs approval".into(),
            created_at: 1,
        });
    state.sync_attention_and_notifications();
    assert_eq!(state.dispatched_sounds.len(), 1);

    // Reset cooldowns to verify remaining events dispatch cleanly.
    state.last_sound_at = None;
    state.sound_cooldowns.clear();

    // 2. TaskDone (Working -> Idle clean turn completion on unfocused terminal).
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart { run_id: None },
    });
    state.sync_attention_and_notifications();
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    state.sync_attention_and_notifications();
    assert_eq!(
        state.dispatched_sounds.last().copied(),
        Some((SoundEvent::TaskDone, AlertSound::Glass))
    );

    // 3. RunFailed.
    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("failure".into()),
            critical_class: Some("no-quiet-wins".into()),
        },
    });
    state.sync_attention_and_notifications();
    assert_eq!(
        state.dispatched_sounds.last().copied(),
        Some((SoundEvent::RunFailed, AlertSound::Basso))
    );

    // 4. VerifyPassed & VerifyFailed + Scheduled + TerminalBell direct checks.
    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state
        .verify
        .start_verify(&tid, 1, proj.clone(), Some("echo ok"), false)
        .expect("start verify");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if state.verify.poll()
            && state.verify.info_for(&tid).state == selt_runtime::verify::VerifyState::Pass
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(15));
    }
    assert_eq!(
        state.verify.info_for(&tid).state,
        selt_runtime::verify::VerifyState::Pass
    );
    state.notify_verify_finished(&tid);
    state.notify_verify_finished(&tid); // deduped by seen_verify_pass_keys
    assert_eq!(
        state
            .dispatched_sounds
            .iter()
            .filter(|(e, _)| *e == SoundEvent::VerifyPassed)
            .count(),
        1
    );
    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state.dispatch_sound_alert(SoundEvent::VerifyFailed);
    state.dispatch_sound_alert(SoundEvent::VerifyFailed); // cooldown
    state.last_sound_at = None;
    state.dispatch_sound_alert(SoundEvent::Scheduled);
    state.last_sound_at = None;
    state.dispatch_sound_alert(SoundEvent::TerminalBell);
    assert_eq!(
        state.dispatched_sounds.to_vec(),
        vec![
            (SoundEvent::Blocked, AlertSound::Ping),
            (SoundEvent::TaskDone, AlertSound::Glass),
            (SoundEvent::RunFailed, AlertSound::Basso),
            (SoundEvent::VerifyPassed, AlertSound::Hero),
            (SoundEvent::VerifyFailed, AlertSound::Sosumi),
            (SoundEvent::Scheduled, AlertSound::Pop),
            (SoundEvent::TerminalBell, AlertSound::Tink),
        ]
    );

    // 5. Respect only_when_unfocused, Off per event, and master disabled switch.
    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state.dispatched_sounds.clear();
    state.prefs.sound_alerts.only_when_unfocused = true;
    state.window_focused = true;
    state.dispatch_sound_alert(SoundEvent::Blocked);
    assert!(state.dispatched_sounds.is_empty());
    state.window_focused = false;
    state.dispatch_sound_alert(SoundEvent::Blocked);
    assert_eq!(
        state.dispatched_sounds,
        vec![(SoundEvent::Blocked, AlertSound::Ping)]
    );

    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state.dispatched_sounds.clear();
    state.prefs.sound_alerts.blocked = AlertSound::Off;
    state.dispatch_sound_alert(SoundEvent::Blocked);
    state.dispatch_sound_alert(SoundEvent::TaskDone);
    assert_eq!(
        state.dispatched_sounds,
        vec![(SoundEvent::TaskDone, AlertSound::Glass)]
    );

    state.last_sound_at = None;
    state.sound_cooldowns.clear();
    state.dispatched_sounds.clear();
    state.prefs.sound_alerts.enabled = false;
    state.dispatch_sound_alert(SoundEvent::TaskDone);
    assert!(state.dispatched_sounds.is_empty());

    // 6. Settings UI: search "sound", open Agent & Alerts, pick & preview sound, persist, mute, reset.
    state.prefs.sound_alerts = SoundAlertsConfig::default();
    let mut rt = test_runtime_with(state);
    rt.update(|s, tx| s.run_command("open-settings", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("settings-modal").is_some());
    rt.update(|s, _| s.settings_search.text = "sound".into());
    rt.frame(1.0 / 60.0);
    assert!(rt.find("settings-tab-agent").is_some());
    rt.click("settings-tab-agent");
    assert!(rt.presented("settings-notify-status-card").is_some());
    assert!(rt.presented("settings-sound-events").is_some());

    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "settings-sound-event-blocked");
    });
    rt.frame(1.0 / 60.0);
    rt.click("settings-sound-event-blocked");
    assert_eq!(rt.state.expanded_sound_event, Some(SoundEvent::Blocked));
    rt.key(rune::KeyEvent::from(rune::Key::Escape));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.active_modal,
        crate::app::ActiveModal::Settings,
        "Esc must collapse sound picker without closing Settings"
    );
    assert!(rt.state.expanded_sound_event.is_none());

    rt.click("settings-sound-event-blocked");
    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "settings-sound-pick-blocked-hero");
    });
    rt.frame(1.0 / 60.0);
    rt.click("settings-sound-pick-blocked-hero");
    assert_eq!(rt.state.prefs.sound_alerts.blocked, AlertSound::Hero);
    assert_eq!(rt.state.previewed_sounds, vec![AlertSound::Hero]);

    let loaded = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(loaded.sound_alerts.blocked, AlertSound::Hero);

    rt.click("settings-sound-preview-blocked");
    assert_eq!(
        rt.state.previewed_sounds,
        vec![AlertSound::Hero, AlertSound::Hero]
    );

    rt.update(|_, tx| {
        tx.scroll_into_view_in("settings-body", "settings-toggle-sound-enabled");
    });
    rt.frame(1.0 / 60.0);
    rt.click("settings-toggle-sound-enabled");
    assert!(!rt.state.prefs.sound_alerts.enabled);
    assert!(rt.state.expanded_sound_event.is_none());
    assert!(rt.find("settings-sound-events").is_none());
    assert!(rt.presented("settings-sound-muted-note").is_some());

    rt.click("settings-reset-defaults");
    assert_eq!(rt.state.prefs.sound_alerts, SoundAlertsConfig::default());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn settings_agent_models_picker_and_delegated_handoff_precedence() {
    use selt_agent::catalog::ModelInfo;
    use selt_agent::providers::ProviderId;
    use selt_runtime::workspace::WorkspaceManager;

    let data_dir = temp_dir("agent-models-data");
    let proj = temp_dir("agent-models-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.set_active_modal(crate::app::ActiveModal::Settings);
    state.settings_tab = crate::settings::SettingsTab::AgentAlerts;
    state.agent_models_ui.loaded = true;
    state.agent_models_ui.authenticated_providers =
        vec![ProviderId::OpenAiCodex, ProviderId::OpenRouter];
    state.agent_models_ui.catalogs.insert(
        ProviderId::OpenAiCodex,
        vec![ModelInfo {
            id: "gpt-6.3-astra".to_string(),
            name: Some("GPT-6.3 Astra".to_string()),
            context: None,
            context_ceiling: None,
            output_limit: None,
            supported_endpoints: Vec::new(),
            reasoning_levels: vec!["low".to_string(), "medium".to_string(), "high".to_string()],
            aliases: Vec::new(),
            supported_parameters: Vec::new(),
            reasoning_supported: Some(true),
        }],
    );
    state.agent_models_ui.catalogs.insert(
        ProviderId::OpenRouter,
        vec![ModelInfo {
            id: "meta/muse-ember-1.1".to_string(),
            name: Some("Muse Ember 1.1".to_string()),
            context: None,
            context_ceiling: None,
            output_limit: None,
            supported_endpoints: Vec::new(),
            reasoning_levels: vec!["low".to_string(), "high".to_string()],
            aliases: Vec::new(),
            supported_parameters: Vec::new(),
            reasoning_supported: Some(true),
        }],
    );

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    assert!(rt.presented("settings-model-summary-toggle").is_some());
    assert!(rt.presented("settings-model-subagent-toggle").is_some());
    assert!(rt.presented("settings-subagent-effort-inherit").is_some());

    // Opening summary picker and pressing Escape collapses picker without closing Settings.
    rt.click("settings-model-summary-toggle");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.agent_models_ui.expanded_picker,
        Some(crate::settings_models::ModelPickerTarget::Summary)
    );
    rt.key(rune::KeyEvent::from(rune::Key::Escape));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, crate::app::ActiveModal::Settings);
    assert!(rt.state.agent_models_ui.expanded_picker.is_none());

    // Pick summary model from OpenRouter.
    rt.click("settings-model-summary-toggle");
    rt.frame(1.0 / 60.0);
    rt.click("settings-model-provider-openrouter");
    rt.frame(1.0 / 60.0);
    rt.click("settings-model-option-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.prefs.summary_model.as_deref(),
        Some("openrouter/meta/muse-ember-1.1")
    );
    assert!(rt.state.agent_models_ui.expanded_picker.is_none());

    // Pick subagent model from OpenRouter + effort.
    rt.click("settings-model-subagent-toggle");
    rt.frame(1.0 / 60.0);
    rt.click("settings-model-provider-openrouter");
    rt.frame(1.0 / 60.0);
    rt.click("settings-model-option-0");
    rt.frame(1.0 / 60.0);
    rt.click("settings-subagent-effort-low");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.prefs.subagent_model.as_deref(),
        Some("openrouter/meta/muse-ember-1.1")
    );
    assert_eq!(rt.state.prefs.subagent_effort.as_deref(), Some("low"));

    // Precedence helper checks:
    // 1) Configured defaults apply when no explicit override.
    assert_eq!(
        rt.state
            .resolve_delegated_handoff_overrides(None, None, None, true),
        (
            Some("openrouter".to_string()),
            Some("meta/muse-ember-1.1".to_string()),
            Some("low".to_string()),
        )
    );
    // 2) Explicit model & effort override configured defaults.
    assert_eq!(
        rt.state.resolve_delegated_handoff_overrides(
            Some("openai-codex".to_string()),
            Some("gpt-6.3-astra".to_string()),
            Some("high".to_string()),
            true,
        ),
        (
            Some("openai-codex".to_string()),
            Some("gpt-6.3-astra".to_string()),
            Some("high".to_string()),
        )
    );
    // 3) Bare model override is preserved (not replaced by configured default).
    assert_eq!(
        rt.state.resolve_delegated_handoff_overrides(
            None,
            Some("gpt-6.3-astra".to_string()),
            None,
            true
        ),
        (
            None,
            Some("gpt-6.3-astra".to_string()),
            Some("low".to_string())
        )
    );
    // 4) Disabled flag ignores configured defaults.
    assert_eq!(
        rt.state
            .resolve_delegated_handoff_overrides(None, None, None, false),
        (None, None, None)
    );

    // Persisted to preferences.json.
    let loaded = WorkspaceManager::new(data_dir.clone()).load_preferences();
    assert_eq!(
        loaded.summary_model.as_deref(),
        Some("openrouter/meta/muse-ember-1.1")
    );
    assert_eq!(
        loaded.subagent_model.as_deref(),
        Some("openrouter/meta/muse-ember-1.1")
    );
    assert_eq!(loaded.subagent_effort.as_deref(), Some("low"));

    // Reset summary model back to default (same as session).
    rt.click("settings-model-summary-toggle");
    rt.frame(1.0 / 60.0);
    rt.click("settings-model-summary-reset");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.prefs.summary_model, None);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}
