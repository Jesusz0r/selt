//! Rune `Runtime` tests for Settings persistence and UI parity polish.

use std::fs;
use std::time::{Duration, Instant};

use rune::{Key, KeyEvent};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::workspace::WorkspaceManager;
use selt_shared::permissions::AgentPermissionMode;
use selt_shared::preferences::ThemeId;

use crate::app::{ActiveModal, ActivePane, AppState, RightPane};
use crate::notifications::ToastTone;
use crate::palette::{PaletteItem, PaletteMode};
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn settings_modal_tabs_persist_editor_terminal_agent_prefs_and_reset() {
    let data_dir = temp_dir("settings-persist");
    let mut rt = test_runtime_with(AppState::with_data_dir(data_dir.clone()));
    rt.update(|s, tx| s.run_command("open-settings", tx));
    rt.frame(1.0 / 60.0);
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
    rt.frame(1.0 / 60.0);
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
    assert_eq!(rt.state.terminals.tabs[1].title, "Agent");

    // Fullscreen command toggles terminal_fullscreen cleanly
    rt.update(|s, tx| s.run_command("fullscreen", tx));
    rt.frame(1.0 / 60.0);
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

    // Minimizing Web Preview hides preview cleanly without adding footer pills; command restores it
    rt.click("preview-minimize");
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(rt.find("restore-preview").is_none());
    rt.update(|s, tx| s.run_command("open-web-preview", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Preview);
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
    state.sync_attention_and_notifications();

    let mut rt = test_runtime_with(state);
    assert!(rt.find("notification-toast").is_none());
    let toast_id = rt.state.stacked_toasts[0].id;
    assert!(rt.presented(&format!("stacked-toast-{toast_id}")).is_some());

    // Clicking toast action button focuses the blocked terminal and clears the toast
    rt.click(&format!("stacked-toast-action-{toast_id}"));
    assert_eq!(rt.state.terminals.active, Some(1));
    assert!(rt.state.stacked_toasts.is_empty());
    assert!(rt.find("stacked-toasts").is_none());

    // Attention popover items are also clickable to focus that terminal
    rt.update(|s, _| s.terminals.activate_tab(0));
    rt.click("topbar-attention-pill");
    let popover_rect = rt
        .presented("attention-popover")
        .expect("attention-popover")
        .0;
    let item_rect = rt
        .presented("attention-item-0")
        .expect("attention-item-0")
        .0;
    let copy_rect = rt
        .presented("attention-item-copy-0")
        .expect("attention-item-copy-0")
        .0;
    assert!(
        copy_rect[2] >= 17.5
            && copy_rect[0] + copy_rect[2] <= popover_rect[0] + popover_rect[2] + 0.5
            && item_rect[0] + item_rect[2] <= copy_rect[0] + 0.5,
        "attention copy button out of bounds or overlaps row: {copy_rect:?} vs {item_rect:?} in {popover_rect:?}"
    );
    rt.click("attention-item-copy-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, ActiveModal::Attention);
    assert_eq!(rt.state.terminals.active, Some(0));

    rt.click("attention-item-0");
    assert_eq!(rt.state.terminals.active, Some(1));
    assert_ne!(rt.state.active_modal, ActiveModal::Attention);
}

#[test]
fn attention_collects_and_routes_approvals_handoffs_failed_runs_and_missed_schedules() {
    use selt_runtime::scheduler::{NewScheduledTask, ScheduledTaskStore, TaskSchedule};
    use selt_shared::subagent_approval::SubagentApprovalRequest;

    let data_dir = temp_dir("attention-all-sources-data");
    let proj_a = temp_dir("attention-all-sources-a");
    let proj_b = temp_dir("attention-all-sources-b");
    fs::write(proj_a.join("README.md"), "# A\n").unwrap();
    fs::write(proj_b.join("README.md"), "# B\n").unwrap();

    // Seed a missed schedule on disk before loading AppState.
    let mut pre = ScheduledTaskStore::load(data_dir.join("schedules.json"));
    let _ = pre
        .create(
            NewScheduledTask {
                title: "Nightly audit".into(),
                prompt: "Audit repo".into(),
                project_key: "general".into(),
                cwd: proj_a.to_string_lossy().to_string(),
                schedule: TaskSchedule::Interval { every_minutes: 60 },
                model: None,
                effort: None,
            },
            1_700_000_000_000,
        )
        .unwrap();
    pre.save().unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    let key_a = state.active_project_key();
    let tid_a = state.terminals.seed_demo_tab("agent-a", b"ready\r\n");
    state
        .previews
        .seed_demo_preview(&key_a, "http://localhost:3000/login", "Login");

    // Switch to project B so project A's preview handoff and terminal are in the background.
    state.open_project_dir(&proj_b).unwrap();
    let tid_b = state.terminals.seed_demo_tab("agent-b", b"ready\r\n");
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_b.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("failure".into()),
            critical_class: Some("no-quiet-wins".into()),
        },
    });
    state
        .plan_board_ui
        .pending_approvals
        .push(SubagentApprovalRequest {
            request_id: "req-1".into(),
            parent_terminal_id: tid_a.clone(),
            run_id: "bg-1".into(),
            command: "cargo test".into(),
            reason: "bash requires approval".into(),
            created_at: 1,
        });

    let entries = crate::notifications::collect_attention_entries(&state);
    assert_eq!(entries.len(), 4, "expected 4 entries, got: {entries:?}");
    let idx_of = |kind| {
        entries
            .iter()
            .position(|e| e.kind == kind)
            .expect("missing expected attention kind")
    };
    let run_failed_idx = idx_of(crate::notifications::AttentionKind::RunFailed);
    let approval_idx = idx_of(crate::notifications::AttentionKind::SubagentApproval);
    let handoff_idx = idx_of(crate::notifications::AttentionKind::PreviewHandoff);
    let missed_idx = idx_of(crate::notifications::AttentionKind::MissedSchedule);

    let mut rt = test_runtime_with(state);

    // 1. Clicking footer status-state opens attention popover; clicking RunFailed focuses & clears it.
    rt.click("status-state");
    assert!(rt.presented("attention-popover").is_some());
    rt.click(&format!("attention-item-{run_failed_idx}"));
    assert_ne!(rt.state.active_modal, ActiveModal::Attention);
    assert!(
        rt.state
            .terminals
            .activity
            .activity_for(&tid_b)
            .unwrap()
            .last_failure
            .is_none()
    );

    // 2. Clicking SubagentApproval focuses parent terminal (project A) and shows approval banner.
    rt.click("topbar-attention-pill");
    assert!(rt.presented("attention-popover").is_some());
    let approval_now = if approval_idx > run_failed_idx {
        approval_idx - 1
    } else {
        approval_idx
    };
    rt.click(&format!("attention-item-{approval_now}"));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_project_key(), key_a);
    assert_eq!(
        rt.state.terminals.active_tab().map(|t| t.id.as_str()),
        Some(tid_a.as_str())
    );
    assert!(rt.presented("activity-subagent-approval").is_some());

    // 3. Clicking PreviewHandoff from project B switches to project A and opens Web Preview.
    rt.update(|s, _| s.select_project_index(1));
    assert_ne!(rt.state.active_project_key(), key_a);
    rt.click("topbar-attention-pill");
    let handoff_now = if handoff_idx > run_failed_idx {
        handoff_idx - 1
    } else {
        handoff_idx
    };
    rt.click(&format!("attention-item-{handoff_now}"));
    assert_eq!(rt.state.active_project_key(), key_a);
    assert_eq!(rt.state.right_pane, crate::app::RightPane::Preview);

    // 4. Clicking MissedSchedule opens Scheduled Tasks panel.
    rt.click("topbar-attention-pill");
    let missed_now = if missed_idx > run_failed_idx {
        missed_idx - 1
    } else {
        missed_idx
    };
    rt.click(&format!("attention-item-{missed_now}"));
    assert_eq!(rt.state.right_pane, crate::app::RightPane::Schedules);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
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
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("github-intake-modal").is_some());
    rt.click("github-send-btn");
    rt.frame(1.0 / 60.0);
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

#[test]
fn terminal_new_agent_command_exists_and_sidecar_edit_opens_without_clobbering_dirty() {
    assert!(
        selt_shared::commands::COMMAND_DEFINITIONS
            .iter()
            .any(|c| c.command == "terminal.new_agent" && c.label == "New Agent (core) Terminal")
    );

    let data_dir = temp_dir("agent-edit-open-data");
    let proj = temp_dir("agent-edit-open-proj");
    let events_dir = temp_dir("agent-edit-open-events");
    fs::write(proj.join("auto.rs"), "pub fn v() -> i32 { 42 }\n").unwrap();
    fs::write(proj.join("dirty.rs"), "original on disk\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
    state.open_project_dir(&proj).unwrap();

    // Pre-open dirty.rs with unsaved local edits.
    state.open_file("dirty.rs", false);
    if let Some(tab) = state.editor.tabs.last_mut() {
        tab.dirty = true;
        if let selt_editor::model::EditorContent::Code { edit, .. } = &mut tab.content {
            **edit = rune::TextEdit::new("unsaved user buffer\n");
        }
    }

    let mut rt = test_runtime_with(state);
    rt.update(|s, _| {
        let term_id = s.terminals.seed_demo_tab("Agent (core) · term-1", b"ready");
        let generation = s.terminals.active_tab().unwrap().generation;
        let log_path = events_dir.join(format!("{term_id}.jsonl"));
        fs::write(
            &log_path,
            format!(
                "{{\"type\":\"tool_end\",\"name\":\"edit\",\"ok\":true,\"path\":\"{}\",\"generation\":{generation}}}\n{{\"type\":\"tool_end\",\"name\":\"edit\",\"ok\":true,\"path\":\"{}\",\"generation\":{generation}}}\n",
                proj.join("auto.rs").display(),
                proj.join("dirty.rs").display()
            ),
        )
        .unwrap();
        s.poll_background();
    });

    assert!(
        rt.state
            .editor
            .tabs
            .iter()
            .any(|t| t.rel_path == "auto.rs" && t.is_preview),
        "auto.rs should open in preview tab after sidecar edit"
    );
    let dirty_tab = rt
        .state
        .editor
        .tabs
        .iter()
        .find(|t| t.rel_path == "dirty.rs")
        .unwrap();
    assert!(dirty_tab.dirty);
    if let selt_editor::model::EditorContent::Code { edit, .. } = &dirty_tab.content {
        assert_eq!(edit.text, "unsaved user buffer\n");
    } else {
        panic!("expected code content");
    }

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
    let _ = fs::remove_dir_all(&events_dir);
}

#[test]
fn terminal_plus_button_and_cmd_t_open_chooser_with_agent_and_shell() {
    let data_dir = temp_dir("terminal-chooser");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_workspace_scene();
    let initial_tabs = state.terminals.tabs.len();

    let mut rt = test_runtime_with(state);

    // 1. Empty terminal state shows New Agent and Open Shell buttons.
    rt.update(|s, _| {
        s.terminals.tabs.clear();
        s.terminals.active = None;
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("terminal-empty-agent").is_some());
    assert!(rt.presented("terminal-empty-shell").is_some());

    // 2. Pressing the + button opens the unified chooser in Agents-first order
    //    (Agents section on top, Terminals section below, only installed CLIs shown).
    rt.click("terminal-new");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminal_chooser.open);
    assert_eq!(
        rt.state.terminal_chooser.mode,
        crate::terminal_chooser::ChooserMode::Agents
    );
    assert_eq!(rt.state.terminal_chooser.selected, 0);
    assert!(rt.presented("terminal-chooser").is_some());
    assert!(rt.presented("terminal-chooser-section-agents").is_some());
    assert!(rt.presented("terminal-chooser-item-agent").is_some());
    assert!(
        rt.state
            .terminal_chooser
            .items
            .iter()
            .any(|item| item.badge == "shell"),
        "Unified chooser opened from Agents must also include Terminals section"
    );
    let first_shell_idx = rt
        .state
        .terminal_chooser
        .items
        .iter()
        .position(|item| item.badge == "shell")
        .expect("expected at least one shell item");
    assert!(
        rt.state.terminal_chooser.items[..first_shell_idx]
            .iter()
            .all(|item| item.badge != "shell"),
        "Agents must precede Terminals when opened from the Agents panel"
    );
    for cli in selt_runtime::terminal::external_cli_options() {
        let shown = rt
            .presented(&format!("terminal-chooser-item-cli-{}", cli.id))
            .is_some();
        assert_eq!(
            shown,
            cli.resolved_path.is_some(),
            "CLI {} visibility mismatch (installed={})",
            cli.id,
            cli.resolved_path.is_some()
        );
    }
    // Deterministic check: installed CLIs appear, missing CLIs are omitted,
    // and Agents section renders above Terminals section.
    let shell_bin = selt_runtime::terminal::default_shell();
    rt.update(|s, _| {
        s.terminal_chooser.open_for(
            crate::terminal_chooser::ChooserMode::Agents,
            vec![
                selt_runtime::terminal::ExternalCliOption {
                    id: "claude",
                    label: "Claude Code",
                    binary: "claude",
                    description: "Anthropic CLI",
                    resolved_path: Some("/usr/local/bin/claude".into()),
                },
                selt_runtime::terminal::ExternalCliOption {
                    id: "codex",
                    label: "Codex",
                    binary: "codex",
                    description: "OpenAI CLI",
                    resolved_path: None,
                },
            ],
            vec![selt_runtime::terminal::ShellOption {
                name: "zsh".into(),
                path: shell_bin.clone(),
            }],
        );
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("terminal-chooser-item-cli-claude").is_some());
    assert!(rt.find("terminal-chooser-item-cli-codex").is_none());
    let agents_rect = rt.presented("terminal-chooser-section-agents").unwrap().0;
    let terms_rect = rt
        .presented("terminal-chooser-section-terminals")
        .unwrap()
        .0;
    assert!(
        agents_rect[1] < terms_rect[1],
        "Agents section ({agents_rect:?}) must render above Terminals ({terms_rect:?}) when opened from Agents"
    );

    // 3. Escape dismisses the chooser.
    rt.key(KeyEvent::from(Key::Escape));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_chooser.open);
    assert!(rt.find("terminal-chooser").is_none());

    // 4. `new-terminal` (Cmd+T) reopens in Agents-first order; arrow keys navigate across
    //    both sections, and pressing `new-terminal` again toggles it closed.
    rt.update(|s, tx| s.run_command("new-terminal", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.terminal_chooser.open);
    assert_eq!(
        rt.state.terminal_chooser.mode,
        crate::terminal_chooser::ChooserMode::Agents
    );
    assert_eq!(rt.state.terminal_chooser.selected, 0);
    rt.update(|s, _| {
        s.terminal_chooser.open_for(
            crate::terminal_chooser::ChooserMode::Agents,
            vec![selt_runtime::terminal::ExternalCliOption {
                id: "claude",
                label: "Claude Code",
                binary: "claude",
                description: "Anthropic CLI",
                resolved_path: Some("/usr/local/bin/claude".into()),
            }],
            vec![selt_runtime::terminal::ShellOption {
                name: "zsh".into(),
                path: shell_bin.clone(),
            }],
        );
    });
    rt.frame(1.0 / 60.0);
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.terminal_chooser.selected, 1);
    // Crossing from last Agent into Terminals section.
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.terminal_chooser.selected, 2);
    assert_eq!(
        rt.state.terminal_chooser.selected_item().map(|i| i.key),
        Some("shell-zsh".to_string())
    );
    rt.key(KeyEvent::from(Key::Up));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.terminal_chooser.selected, 1);

    // Pressing Cmd+T again toggles the chooser closed cleanly.
    rt.update(|s, tx| s.run_command("new-terminal", tx));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_chooser.open);

    // 5. Cross-launch (Agents -> Terminal): opening Cmd+T from Agents and clicking a shell
    //    spawns into RightPane::Shell AND transfers keyboard focus to `shell-terminal-viewport`.
    rt.update(|s, _| s.seed_workspace_scene());
    rt.frame(1.0 / 60.0);
    let initial_shells = rt.state.shells.tabs.len();
    rt.update(|s, tx| s.run_command("new-terminal", tx));
    assert_eq!(
        rt.state.terminal_chooser.mode,
        crate::terminal_chooser::ChooserMode::Agents
    );
    rt.update(|s, _| {
        s.terminal_chooser.open_for(
            crate::terminal_chooser::ChooserMode::Agents,
            Vec::new(),
            vec![selt_runtime::terminal::ShellOption {
                name: "sh".into(),
                path: shell_bin.clone(),
            }],
        );
    });
    rt.frame(1.0 / 60.0);
    rt.click("terminal-chooser-item-shell-sh");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_chooser.open);
    assert_eq!(rt.state.right_pane, RightPane::Shell);
    assert_eq!(rt.state.active_pane, ActivePane::Shell);
    assert_eq!(rt.state.shells.tabs.len(), initial_shells + 1);
    assert_eq!(rt.state.terminals.tabs.len(), initial_tabs);
    assert_eq!(rt.presented_focus_key(), Some("shell-terminal-viewport"));

    // 6. Cross-launch (Terminals -> Agent): with focus on the Terminals pane, Cmd+T opens
    //    the same modal in Terminals-first order (Terminals above Agents). Launching an agent
    //    even while the Agents pane was hidden reveals it AND transfers focus to `terminal-viewport`.
    rt.update(|s, _| {
        s.show_terminal = false;
    });
    rt.frame(1.0 / 60.0);
    rt.update(|s, tx| s.run_command("new-terminal", tx));
    assert!(rt.state.terminal_chooser.open);
    assert_eq!(
        rt.state.terminal_chooser.mode,
        crate::terminal_chooser::ChooserMode::Shells
    );
    rt.update(|s, _| {
        s.terminal_chooser.open_for(
            crate::terminal_chooser::ChooserMode::Shells,
            vec![selt_runtime::terminal::ExternalCliOption {
                id: "test-cli",
                label: "Test CLI",
                binary: "sh",
                description: "Deterministic test CLI",
                resolved_path: Some(shell_bin.clone()),
            }],
            vec![selt_runtime::terminal::ShellOption {
                name: "sh".into(),
                path: shell_bin.clone(),
            }],
        );
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.terminal_chooser.selected, 0);
    assert_eq!(rt.state.terminal_chooser.items[0].badge, "shell");
    let terms_rect_2 = rt
        .presented("terminal-chooser-section-terminals")
        .unwrap()
        .0;
    let agents_rect_2 = rt.presented("terminal-chooser-section-agents").unwrap().0;
    assert!(
        terms_rect_2[1] < agents_rect_2[1],
        "Terminals section ({terms_rect_2:?}) must render above Agents ({agents_rect_2:?}) when opened from Terminals"
    );
    assert!(rt.presented("terminal-chooser-item-agent").is_some());
    assert!(rt.presented("terminal-chooser-item-cli-test-cli").is_some());

    rt.click("terminal-chooser-item-cli-test-cli");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_chooser.open);
    assert!(rt.state.show_terminal);
    assert_eq!(rt.state.active_pane, ActivePane::Terminal);
    assert_eq!(rt.state.terminals.tabs.len(), initial_tabs + 1);
    assert_eq!(rt.presented_focus_key(), Some("terminal-viewport"));

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn welcome_placeholder_and_roster_restore_replace_auto_shell() {
    let data_dir = temp_dir("welcome-roster");
    let proj = temp_dir("welcome-proj");

    // Fresh startup with no saved roster stays at 0 tabs and shows welcome actions.
    let mut state = AppState::with_data_dir(data_dir.clone());
    crate::terminal_chooser::restore_active_roster(&mut state);
    assert!(state.terminals.tabs.is_empty());

    let mut rt = test_runtime_with(state);
    assert!(rt.presented("terminal-empty").is_some());
    assert!(rt.presented("terminal-empty-agent").is_some());
    assert!(rt.presented("terminal-empty-shell").is_some());
    assert!(rt.presented("terminal-empty-open-folder").is_some());

    // Opening a project keeps Open folder hidden inside welcome state.
    rt.update(|s, _| {
        s.open_project_dir(&proj).unwrap();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("terminal-empty-open-folder").is_none());

    // Saving a shell tab to the project's roster restores it in a fresh AppState.
    rt.update(|s, _| {
        s.terminals
            .spawn_shell_path(proj.clone(), "/bin/sh".to_string())
            .unwrap();
        crate::terminal_chooser::save_active_roster(s);
    });
    assert_eq!(rt.state.terminals.tabs.len(), 1);

    let mut reopened = AppState::with_data_dir(data_dir.clone());
    reopened.open_project_dir(&proj).unwrap();
    crate::terminal_chooser::restore_active_roster(&mut reopened);
    assert_eq!(reopened.terminals.tabs.len(), 1);
    assert_eq!(
        reopened.terminals.tabs[0].title,
        proj.file_name().unwrap().to_string_lossy()
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn project_switch_isolates_terminals_and_terminal_links_open_files_and_urls() {
    let data_dir = temp_dir("proj-iso-data");
    let proj_a = temp_dir("proj-iso-a");
    let proj_b = temp_dir("proj-iso-b");
    fs::create_dir_all(proj_a.join("src")).unwrap();
    fs::write(
        proj_a.join("src/main.rs"),
        "fn first() {}\nfn second_target() {}\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_a).unwrap();
    state
        .terminals
        .spawn_shell_path(proj_a.clone(), "/bin/sh".to_string())
        .unwrap();
    let mut rt = test_runtime_with(state);

    // Project A has 1 visible terminal tab.
    assert!(rt.presented("terminal-tab-0").is_some());

    // Open Project B -> terminal switches context cleanly and shows welcome placeholder.
    rt.update(|s, _| {
        s.open_project_dir(&proj_b).unwrap();
        crate::terminal_chooser::sync_terminals_for_active_project(s);
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("terminal-tab-0").is_none());
    assert!(rt.presented("terminal-empty").is_some());

    // Switch back to Project A -> Project A's tab reappears intact.
    rt.update(|s, _| s.select_project_index(0));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("terminal-tab-0").is_some());

    // File link opens in editor at the target line/column; web URL enqueues open_url.
    rt.update(|s, tx| {
        crate::terminal_chooser::open_terminal_link(
            s,
            selt_terminal::links::TerminalLinkTarget::File {
                path: "src/main.rs".into(),
                line: Some(2),
                column: Some(5),
            },
            tx,
        );
        crate::terminal_chooser::open_terminal_link(
            s,
            selt_terminal::links::TerminalLinkTarget::WebUrl("https://example.com".into()),
            tx,
        );
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("src/main.rs")
    );
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    let urls = rt.take_url_requests();
    assert_eq!(urls, vec!["https://example.com".to_string()]);

    // External absolute file link outside the active project opens editable in Editor and saves
    // while preserving Unix permissions.
    let ext_dir = temp_dir("ext-link-dir");
    let ext_file = ext_dir.join("ui_ux_audit.md");
    fs::write(&ext_file, "# Audit\nline two\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&ext_file, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let ext_path_str = ext_file.to_string_lossy().into_owned();
    rt.update(|s, tx| {
        crate::terminal_chooser::open_terminal_link(
            s,
            selt_terminal::links::TerminalLinkTarget::File {
                path: ext_path_str.clone(),
                line: Some(2),
                column: Some(1),
            },
            tx,
        );
    });
    rt.frame(1.0 / 60.0);
    let active_tab = rt
        .state
        .editor
        .active_tab()
        .expect("external file tab opened");
    assert!(!active_tab.read_only);
    assert_eq!(active_tab.title, "ui_ux_audit.md");
    assert_eq!(rt.state.right_pane, RightPane::Editor);

    rt.update(|s, _| {
        if let Some(edit) = s.editor.active_text_edit_mut() {
            edit.text.push_str("line three\n");
        }
        s.on_after_editor_edit();
        s.save_active_file();
    });
    assert_eq!(
        fs::read_to_string(&ext_file).unwrap(),
        "# Audit\nline two\nline three\n"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(&ext_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "external save must preserve Unix permissions");
    }

    // Omnibar surfaces external absolute paths and maps in-project absolute paths to relative ones.
    rt.update(|s, tx| {
        s.open_palette(crate::palette::PaletteMode::QuickOpen, tx);
        s.palette.query.text = ext_path_str.clone();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    assert!(matches!(
        rt.state.palette.selected_item(),
        Some(PaletteItem::File(m)) if m.rel_path.ends_with("ui_ux_audit.md")
    ));
    let in_proj_abs = proj_a.join("src/main.rs").to_string_lossy().into_owned();
    rt.update(|s, _| {
        s.palette.query.text = in_proj_abs.clone();
        let root = s.active_root();
        s.palette.refresh_results(root.as_deref());
    });
    assert!(matches!(
        rt.state.palette.selected_item(),
        Some(PaletteItem::File(m)) if m.rel_path == "src/main.rs"
    ));

    let _ = fs::remove_dir_all(&ext_dir);
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_a);
    let _ = fs::remove_dir_all(&proj_b);
}

#[test]
fn explorer_keyboard_navigates_expands_opens_renames_deletes_and_type_aheads() {
    let data_dir = temp_dir("kbd-nav-data");
    let proj = temp_dir("kbd-nav-proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(proj.join("Cargo.toml"), "[package]\nname = \"k\"\n").unwrap();
    fs::write(proj.join("README.md"), "# readme\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state.show_explorer = true;
    let mut rt = test_runtime_with(state);

    // Tree order (dirs first): src (0), Cargo.toml (1), README.md (2).
    assert!(rt.presented("explorer-tree").is_some());
    rt.update(|_, tx| tx.focus("explorer-tree", true));
    rt.frame(1.0 / 60.0);

    // ArrowRight on collapsed `src` expands it without leaving `src`.
    rt.key(rune::Key::Right.into());
    rt.frame(1.0 / 60.0);
    assert!(rt.state.expanded_dirs.contains("src"));
    assert_eq!(rt.state.explorer_kbd.selected_rel.as_deref(), Some("src"));
    assert!(rt.presented("tree-file-src/main.rs").is_some());

    // ArrowRight on already-expanded `src` steps into `src/main.rs`.
    rt.key(rune::Key::Right.into());
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.explorer_kbd.selected_rel.as_deref(),
        Some("src/main.rs")
    );

    // Enter opens the selected file pinned in Editor.
    rt.key(rune::Key::Enter.into());
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, RightPane::Editor);
    assert_eq!(
        rt.state.editor.active_tab().map(|t| t.rel_path.as_str()),
        Some("src/main.rs")
    );

    // ArrowLeft on `src/main.rs` jumps back to parent `src`; second ArrowLeft collapses `src`.
    rt.update(|_, tx| tx.focus("tree-file-src/main.rs", true));
    rt.frame(1.0 / 60.0);
    rt.key(rune::Key::Left.into());
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.explorer_kbd.selected_rel.as_deref(), Some("src"));
    rt.key(rune::Key::Left.into());
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.expanded_dirs.contains("src"));

    // Type-ahead 'r' jumps to README.md; Backspace edits type-ahead without deleting!
    rt.key(rune::Key::Text("r".into()).into());
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.explorer_kbd.selected_rel.as_deref(),
        Some("README.md")
    );
    rt.key(rune::Key::Backspace.into());
    rt.frame(1.0 / 60.0);
    assert!(rt.state.pending_delete.is_none());

    // F2 starts inline rename, Escape cancels, then Delete arms delete confirm.
    rt.update(|_, tx| tx.focus("tree-file-README.md", true));
    rt.frame(1.0 / 60.0);
    rt.key(rune::Key::Function(2).into());
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.rename_target.as_ref().map(|t| t.rel_path.as_str()),
        Some("README.md")
    );
    rt.key(rune::Key::Escape.into());
    rt.frame(1.0 / 60.0);
    assert!(rt.state.rename_target.is_none());

    rt.update(|_, tx| tx.focus("tree-file-README.md", true));
    rt.frame(1.0 / 60.0);
    rt.key(rune::Key::Delete.into());
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .pending_delete
            .as_ref()
            .map(|d| d.rel_path.as_str()),
        Some("README.md")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn terminal_drop_hover_and_path_insertion_respect_tab_kind() {
    let data_dir = temp_dir("drop-data");
    let proj = temp_dir("drop-proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    let sample = proj.join("src/lib.rs");
    fs::write(&sample, "pub fn ok() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj).unwrap();
    state
        .terminals
        .spawn_shell_path(proj.clone(), "/bin/sh".to_string())
        .unwrap();
    let mut rt = test_runtime_with(state);

    // Drop hover renders highlight overlay inside terminal viewport.
    rt.update(|s, _| s.terminal_drop_hover = true);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("terminal-drop-highlight").is_some());

    // Dropping files clears hover and formats POSIX shell paths for shell tabs.
    rt.update(|s, _| {
        crate::terminal_chooser::drop_files_into_terminal(s, vec![sample.clone()]);
    });
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.terminal_drop_hover);
    assert!(rt.find("terminal-drop-highlight").is_none());
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.message == "Inserted 1 dropped path")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj);
}

#[test]
fn scheduled_task_long_toasts_wrap_and_stay_within_bounds() {
    let data_dir = temp_dir("long-toast-data");
    for theme in [
        selt_shared::preferences::ThemeId::Dark,
        selt_shared::preferences::ThemeId::Light,
    ] {
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.prefs.theme = theme;
        state.seed_workspace_scene();
        state.terminals.seed_demo_tab("term-sched", b"ready\r\n");
        state.terminals.activate_tab(0);

        let long_title = "Nightly integration verification and release readiness audit for https://example.com/very/long/unbreakable_path_segment_without_any_spaces_abcdefghijklmnopqrstuvwxyz_0123456789_0123456789 and extra trailing words to exceed three wrapped lines comfortably";
        state.push_actionable_toast(
            ToastTone::Warning,
            "Missed schedule",
            format!("Missed scheduled task: {long_title}"),
            Some("missed-schedule::sched-1::1".into()),
            Some(crate::notifications::ToastAction::Schedule(
                "sched-1".into(),
            )),
        );
        state.push_toast(
            ToastTone::Error,
            format!("Scheduled task error: {long_title}"),
        );
        state.push_toast(ToastTone::Success, format!("Update ready: {long_title}"));
        // Pushing an identical (tone, message) must coalesce instead of evicting other toasts.
        state.push_toast(
            ToastTone::Error,
            format!("Scheduled task error: {long_title}"),
        );
        assert_eq!(state.stacked_toasts.len(), 3);

        state.right_pane = RightPane::Schedules;
        state.schedules_ui.store.load_error = Some(format!(
            "Could not parse /Users/example/very/long/path/without/spaces/{long_title}/schedules.json: expected value at line 1 column 1"
        ));
        state.schedules_ui.form_open = true;
        state.schedules_ui.form_error = Some(format!(
            "Unknown provider 'custom' in model override 'custom/{long_title}'"
        ));

        let env = rune::Env {
            system_dark: theme == selt_shared::preferences::ThemeId::Dark,
            scale: 2.0,
        };
        let mut rt = rune::Runtime::new(state, crate::view, (960.0, 600.0), env);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        let [win_w, win_h] = rt.state.window_span;
        assert_eq!((win_w, win_h), (960.0, 600.0));

        assert!(rt.find("notification-toast").is_none());
        let stack_rect = rt.presented("stacked-toasts").expect("stacked-toasts").0;
        assert!(
            stack_rect[0] >= 0.0 && stack_rect[0] + stack_rect[2] <= win_w + 0.5,
            "stack out of horizontal bounds: {stack_rect:?}"
        );

        let toast_ids: Vec<u64> = rt.state.stacked_toasts.iter().map(|t| t.id).collect();
        assert_eq!(toast_ids.len(), 3);
        for (i, id) in toast_ids.iter().enumerate() {
            let row_rect = rt
                .presented(&format!("stacked-toast-{id}"))
                .expect("stacked-toast")
                .0;
            let text_rect = rt
                .presented(&format!("stacked-toast-text-{id}"))
                .expect("stacked-toast-text")
                .0;
            let copy_rect = rt
                .presented(&format!("stacked-toast-copy-{id}"))
                .expect("stacked-toast-copy")
                .0;
            let dismiss_rect = rt
                .presented(&format!("stacked-toast-dismiss-{id}"))
                .expect("stacked-toast-dismiss")
                .0;

            assert!(row_rect[0] >= 0.0, "toast {id} left: {}", row_rect[0]);
            assert!(row_rect[2] <= 340.5, "toast {id} width: {}", row_rect[2]);
            assert!(
                row_rect[0] + row_rect[2] <= win_w + 0.5,
                "toast {id} right {} > win_w {win_w}",
                row_rect[0] + row_rect[2]
            );
            assert!(
                row_rect[1] + row_rect[3] <= win_h - 32.0,
                "toast {id} bottom {} overlaps status bar (win_h {win_h})",
                row_rect[1] + row_rect[3]
            );
            assert!(
                text_rect[3] > 28.0 && text_rect[3] <= 58.0,
                "toast {id} text height {} must wrap onto multiple lines and clamp to 3 lines",
                text_rect[3]
            );
            assert!(
                copy_rect[2] >= 17.5 && copy_rect[0] + copy_rect[2] <= dismiss_rect[0] + 0.5,
                "toast {id} copy button out of bounds or overlaps dismiss: {copy_rect:?} vs {dismiss_rect:?}"
            );
            assert!(
                dismiss_rect[2] >= 17.5
                    && dismiss_rect[0] + dismiss_rect[2] <= row_rect[0] + row_rect[2] + 0.5,
                "toast {id} dismiss out of bounds: {dismiss_rect:?}"
            );
            if i == 0 {
                let action_rect = rt
                    .presented(&format!("stacked-toast-action-{id}"))
                    .expect("stacked-toast-action")
                    .0;
                assert!(
                    action_rect[0] + action_rect[2] <= row_rect[0] + row_rect[2] + 0.5
                        && action_rect[1] + action_rect[3] <= row_rect[1] + row_rect[3] + 0.5,
                    "action button out of bounds: {action_rect:?}"
                );
            } else {
                assert!(
                    text_rect[0] + text_rect[2] <= copy_rect[0] + 0.5,
                    "toast {id} text right {} overlaps copy left {}",
                    text_rect[0] + text_rect[2],
                    copy_rect[0]
                );
            }
        }

        // Schedules panel banners/errors wrap cleanly inside the pane bounds.
        let pane_rect = rt.presented("schedules-pane").expect("schedules-pane").0;
        let load_err_rect = rt
            .presented("schedules-load-error-text")
            .expect("schedules-load-error-text")
            .0;
        let load_copy_rect = rt
            .presented("schedules-load-error-copy")
            .expect("schedules-load-error-copy")
            .0;
        assert!(
            load_err_rect[0] + load_err_rect[2] <= pane_rect[0] + pane_rect[2] + 0.5
                && load_err_rect[3] > 24.0,
            "load error text must wrap within schedules-pane: {load_err_rect:?} vs {pane_rect:?}"
        );
        assert!(
            load_copy_rect[2] >= 17.5
                && load_copy_rect[0] + load_copy_rect[2] <= pane_rect[0] + pane_rect[2] + 0.5,
            "load error copy button out of bounds: {load_copy_rect:?} vs {pane_rect:?}"
        );
        if let Some((form_err_rect, _)) = rt.presented("schedules-form-error") {
            let form_copy_rect = rt
                .presented("schedules-form-error-copy")
                .expect("schedules-form-error-copy")
                .0;
            assert!(
                form_err_rect[0] + form_err_rect[2] <= pane_rect[0] + pane_rect[2] + 0.5
                    && form_err_rect[3] > 24.0,
                "form error text must wrap within schedules-pane: {form_err_rect:?} vs {pane_rect:?}"
            );
            assert!(
                form_copy_rect[2] >= 17.5
                    && form_copy_rect[0] + form_copy_rect[2] <= pane_rect[0] + pane_rect[2] + 0.5
                    && form_err_rect[0] + form_err_rect[2] <= form_copy_rect[0] + 0.5,
                "form error copy button out of bounds or overlaps text: {form_copy_rect:?} vs {form_err_rect:?} in {pane_rect:?}"
            );
        }

        rt.click(&format!("stacked-toast-dismiss-{}", toast_ids[0]));
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.stacked_toasts.len(), 2);
    }

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn preview_error_and_crash_cards_expose_copy_button_within_bounds() {
    let data_dir = temp_dir("preview-error-copy");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_preview_scene();
    let preview_id = state
        .previews
        .active_session()
        .expect("seeded preview session")
        .state
        .preview_id
        .clone();
    state.previews.seed_demo_preview_failure(
        &preview_id,
        Some("Web Preview browser engine exited unexpectedly (signal SIGTRAP (5))"),
        None,
    );

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    let card_rect = rt
        .presented("preview-crash-card")
        .expect("preview-crash-card")
        .0;
    let copy_rect = rt
        .presented("preview-crash-copy")
        .expect("preview-crash-copy")
        .0;
    let restart_rect = rt
        .presented("preview-restart-sidecar")
        .expect("preview-restart-sidecar")
        .0;
    assert!(
        copy_rect[0] >= card_rect[0] - 0.5
            && copy_rect[0] + copy_rect[2] <= restart_rect[0] + 0.5
            && restart_rect[0] + restart_rect[2] <= card_rect[0] + card_rect[2] + 0.5,
        "crash card buttons out of bounds or overlapping: copy={copy_rect:?} restart={restart_rect:?} card={card_rect:?}"
    );
    rt.click("preview-crash-copy");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.previews.sidecar_crashed());

    rt.update(|s, _| {
        s.previews.seed_demo_preview_failure(
            &preview_id,
            None,
            Some("ERR_CONNECTION_REFUSED at http://localhost:3000/dashboard"),
        );
    });
    rt.frame(1.0 / 60.0);
    let err_card_rect = rt
        .presented("preview-error-card")
        .expect("preview-error-card")
        .0;
    let err_copy_rect = rt
        .presented("preview-error-copy")
        .expect("preview-error-copy")
        .0;
    let retry_rect = rt
        .presented("preview-retry-load")
        .expect("preview-retry-load")
        .0;
    assert!(
        err_copy_rect[0] >= err_card_rect[0] - 0.5
            && err_copy_rect[0] + err_copy_rect[2] <= retry_rect[0] + 0.5
            && retry_rect[0] + retry_rect[2] <= err_card_rect[0] + err_card_rect[2] + 0.5,
        "error card buttons out of bounds or overlapping: copy={err_copy_rect:?} retry={retry_rect:?} card={err_card_rect:?}"
    );
    rt.click("preview-error-copy");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .previews
            .session_by_id(&preview_id)
            .and_then(|s| s.state.last_load_error.as_deref()),
        Some("ERR_CONNECTION_REFUSED at http://localhost:3000/dashboard"),
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn modal_scoped_toast_dismiss_does_not_close_settings_or_pierce_through() {
    let data_dir = temp_dir("modal-toast-scope");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_workspace_scene();
    state.set_active_modal(ActiveModal::Settings);
    state.push_toast(ToastTone::Error, "Background error while settings open");
    state.push_actionable_toast(
        ToastTone::Warning,
        "Needs attention",
        "Agent blocked in background",
        Some("blocked::term-1".into()),
        Some(crate::notifications::ToastAction::Terminal("term-1".into())),
    );
    let simple_id = state.stacked_toasts[0].id;
    let action_id = state.stacked_toasts[1].id;

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.active_modal, ActiveModal::Settings);

    rt.click(&format!("stacked-toast-copy-{simple_id}"));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.stacked_toasts.len(), 2);
    assert_eq!(
        rt.state.active_modal,
        ActiveModal::Settings,
        "copying a stacked toast must not dismiss Settings modal"
    );

    rt.click(&format!("stacked-toast-dismiss-{simple_id}"));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.stacked_toasts.len(), 1);
    assert_eq!(
        rt.state.active_modal,
        ActiveModal::Settings,
        "dismissing a stacked toast must not dismiss Settings modal"
    );

    rt.click(&format!("stacked-toast-dismiss-{action_id}"));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.stacked_toasts.is_empty());
    assert_eq!(
        rt.state.active_modal,
        ActiveModal::Settings,
        "dismissing actionable toast must not dismiss Settings modal"
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn toasts_and_notification_notices_arm_wake_and_auto_expire_without_reappearing() {
    use std::time::{Duration, Instant};

    let data_dir = temp_dir("toast-auto-expire");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.seed_workspace_scene();
    state.terminals.seed_demo_tab("term-1", b"ready\r\n");
    let tid_2 = state.terminals.seed_demo_tab("term-2", b"waiting\r\n");
    state.terminals.activate_tab(0);

    let mut rt = test_runtime_with(state);
    rt.poll = Some(crate::poll_app);
    rt.frame(1.0 / 60.0);
    assert!(rt.state.next_toast_expiry_delay().is_none());
    assert!(!rt.state.toast_wake_armed);
    assert!(
        rt.wake_deadline().is_none(),
        "no toast wake should be armed before any toast exists"
    );

    // Raise both a Warning actionable toast (blocked background terminal) and an Info toast.
    rt.update(|s, _| {
        s.terminals.activity.apply_sidecar_event(&SidecarEvent {
            terminal_id: tid_2.clone(),
            generation: 1,
            kind: SidecarEventKind::PermissionRequest {
                reason: "Approve bash command".into(),
            },
        });
        s.sync_attention_and_notifications();
        s.push_toast(ToastTone::Info, "Saved file");
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.stacked_toasts.len(), 2);
    let warn_id = rt.state.stacked_toasts[0].id;
    let info_id = rt.state.stacked_toasts[1].id;
    assert!(rt.presented(&format!("stacked-toast-{warn_id}")).is_some());
    assert!(rt.presented(&format!("stacked-toast-{info_id}")).is_some());
    assert!(
        rt.wake_deadline().is_some(),
        "active toasts must arm WakeKey(4) in Rune runtime"
    );

    // Expire the Info toast (3.5s) while the Warning toast (5.5s) stays alive.
    rt.state.stacked_toasts[1].created_at = Instant::now()
        .checked_sub(Duration::from_secs(4))
        .expect("backdate info toast");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.stacked_toasts.len(), 1);
    assert!(rt.presented(&format!("stacked-toast-{warn_id}")).is_some());
    assert!(
        rt.wake_deadline().is_some(),
        "wake must remain armed while warning toast has not expired"
    );

    // Expire the Warning toast (5.5s): disappears, wake is cancelled, and Attention stays intact.
    rt.state.stacked_toasts[0].created_at = Instant::now()
        .checked_sub(Duration::from_secs(7))
        .expect("backdate warning toast");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.stacked_toasts.is_empty());
    assert!(rt.find("stacked-toasts").is_none());
    assert!(rt.state.next_toast_expiry_delay().is_none());
    assert!(!rt.state.toast_wake_armed);
    assert!(
        rt.wake_deadline().is_none(),
        "wake must be cancelled once all toasts expire"
    );

    // Subsequent sync_attention_and_notifications must not re-pop the expired toast while
    // keeping the unresolved entry in the persistent Attention list.
    rt.state.sync_attention_and_notifications();
    assert!(rt.state.stacked_toasts.is_empty());
    assert!(
        crate::notifications::collect_attention_entries(&rt.state)
            .iter()
            .any(|e| e.terminal_id == tid_2),
        "unresolved blocked terminal must remain in Attention after toast auto-dismisses"
    );

    // Manual dismiss via `stacked-toast-dismiss-{id}` disarms WakeKey(4) in the same frame.
    rt.update(|s, _| {
        s.push_actionable_toast(
            ToastTone::Success,
            "Turn finished",
            "Session 2 finished its turn",
            Some(format!("done::{tid_2}")),
            Some(crate::notifications::ToastAction::Terminal(tid_2.clone())),
        );
    });
    rt.frame(1.0 / 60.0);
    let manual_id = rt.state.stacked_toasts[0].id;
    assert!(rt.state.toast_wake_armed);
    assert!(rt.wake_deadline().is_some());
    rt.click(&format!("stacked-toast-dismiss-{manual_id}"));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.stacked_toasts.is_empty());
    assert!(!rt.state.toast_wake_armed);
    assert!(
        rt.wake_deadline().is_none(),
        "manual toast dismiss must cancel WakeKey(4) in the same frame"
    );

    // Clicking directly onto the notifying terminal tab clears its toast and disarms wake.
    rt.update(|s, _| {
        s.terminals.activate_tab(0);
        s.push_actionable_toast(
            ToastTone::Success,
            "Turn finished",
            "Session 2 finished its turn",
            Some(format!("done::{tid_2}")),
            Some(crate::notifications::ToastAction::Terminal(tid_2.clone())),
        );
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.stacked_toasts.len(), 1);
    assert!(rt.state.toast_wake_armed);
    let vis_idx = rt
        .state
        .terminals
        .visible_tab_indices()
        .iter()
        .position(|&i| rt.state.terminals.tabs[i].id == tid_2)
        .expect("tid_2 visible");
    rt.click(&format!("terminal-tab-{vis_idx}"));
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state.stacked_toasts.is_empty(),
        "clicking the notifying terminal tab must immediately clear its toast"
    );
    assert!(!rt.state.toast_wake_armed);
    assert!(rt.wake_deadline().is_none());

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn unified_notifications_dedup_preview_handoff_schedule_and_dispatch_os_targets() {
    use selt_runtime::plan_board::{PlanTask, PlanTaskState};
    use selt_runtime::scheduler::{NewScheduledTask, TaskSchedule};
    use selt_runtime::verify::VerifyState;

    let data_dir = temp_dir("unified-notify-dedup");
    let proj_dir = temp_dir("unified-notify-dedup-proj");
    fs::create_dir_all(&proj_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let _tid_active = state.terminals.seed_demo_tab("agent-1", b"ready\r\n");
    let tid_bg = state.terminals.seed_demo_tab("agent-bg", b"ready\r\n");
    state.terminals.activate_tab(0);
    state.window_focused = false;

    // 1. Preview Handoff produces ONE toast + ONE OS notification with target "preview:<pid>".
    let preview_id =
        state
            .previews
            .seed_demo_preview(&proj_key, "http://localhost:3000/login", "Login");
    state.sync_attention_and_notifications();
    assert_eq!(state.stacked_toasts.len(), 1);
    assert_eq!(
        state.stacked_toasts[0].action,
        Some(crate::notifications::ToastAction::PreviewHandoff(
            preview_id.clone()
        ))
    );
    let expected_handoff_key = format!("preview-handoff::{preview_id}::1");
    let expected_handoff_target = format!("preview:{preview_id}");
    assert!(
        state
            .dispatched_os_notifications
            .iter()
            .any(|(k, _, _, t)| {
                k == &expected_handoff_key && t.as_deref() == Some(expected_handoff_target.as_str())
            })
    );

    // Clicking the OS notification target opens that preview and clears its toast.
    let mut rt = test_runtime_with(state);
    rt.update(|s, tx| {
        s.focus_notification_target(&expected_handoff_target, tx);
    });
    assert_eq!(rt.state.right_pane, RightPane::Preview);
    assert!(rt.state.stacked_toasts.is_empty());

    // 2. Missed schedule produces ONE toast + ONE OS notification with target "schedule:<id>".
    rt.state.dispatched_os_notifications.clear();
    rt.state.window_focused = false;
    let task = rt
        .state
        .schedules_ui
        .store
        .create(
            NewScheduledTask {
                title: "Nightly audit".into(),
                prompt: "Run audit".into(),
                project_key: proj_key.clone(),
                cwd: proj_dir.to_string_lossy().into_owned(),
                schedule: TaskSchedule::Interval { every_minutes: 60 },
                model: None,
                effort: None,
            },
            1_700_000_000_000,
        )
        .expect("create schedule");
    let sched_id = task.id.clone();
    let _ = rt.state.poll_scheduled_tasks_at(1_700_100_000_000);
    assert_eq!(
        rt.state
            .stacked_toasts
            .iter()
            .filter(|t| {
                t.action
                    == Some(crate::notifications::ToastAction::Schedule(
                        sched_id.clone(),
                    ))
            })
            .count(),
        1
    );
    let expected_sched_target = format!("schedule:{sched_id}");
    assert!(
        rt.state
            .dispatched_os_notifications
            .iter()
            .any(|(_, _, _, t)| t.as_deref() == Some(expected_sched_target.as_str()))
    );
    rt.update(|s, tx| {
        s.focus_notification_target(&expected_sched_target, tx);
    });
    assert_eq!(rt.state.right_pane, RightPane::Schedules);
    assert!(rt.state.stacked_toasts.iter().all(|t| !matches!(
        t.action,
        Some(crate::notifications::ToastAction::Schedule(_))
    )));

    // 3. VerifyFailed + active Plan task on the same background terminal raises only ONE alert.
    rt.state.stacked_toasts.clear();
    rt.state.dispatched_os_notifications.clear();
    rt.state.seen_attention_keys.clear();
    rt.state.window_focused = false;
    rt.state
        .verify
        .start_verify(&tid_bg, 1, proj_dir.clone(), Some("false"), false)
        .expect("start failing verify");
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if rt.state.verify.poll() && rt.state.verify.info_for(&tid_bg).state == VerifyState::Fail {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(rt.state.verify.info_for(&tid_bg).state, VerifyState::Fail);
    rt.state.plan_board_ui.tasks.push(PlanTask {
        id: None,
        text: "Fix failing check".into(),
        paths: Vec::new(),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        state: PlanTaskState::Active,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: Some(tid_bg.clone()),
        owner_session_id: None,
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: None,
        review_round: 0,
    });
    rt.state.sync_attention_and_notifications();
    let verify_toasts: Vec<_> = rt
        .state
        .stacked_toasts
        .iter()
        .filter(|t| t.action == Some(crate::notifications::ToastAction::Terminal(tid_bg.clone())))
        .collect();
    assert_eq!(verify_toasts.len(), 1);
    assert_eq!(verify_toasts[0].title, Some("Verify failed"));
    assert_eq!(
        rt.state
            .dispatched_os_notifications
            .iter()
            .filter(|(_, _, _, t)| t.as_deref() == Some(tid_bg.as_str()))
            .count(),
        1
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn subagent_approval_targets_selected_request_id_and_run_failed_clears_on_jump() {
    use selt_shared::subagent_approval::SubagentApprovalRequest;

    let data_dir = temp_dir("attention-approval-id");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let tid_a = state.terminals.seed_demo_tab("term-a", b"ready\r\n");
    let tid_b = state.terminals.seed_demo_tab("term-b", b"ready\r\n");
    state.plan_board_ui.pending_approvals.extend([
        SubagentApprovalRequest {
            request_id: "req-1".into(),
            parent_terminal_id: tid_a.clone(),
            run_id: "bg-1".into(),
            command: "cargo check".into(),
            reason: "bash".into(),
            created_at: 1,
        },
        SubagentApprovalRequest {
            request_id: "req-2".into(),
            parent_terminal_id: tid_b.clone(),
            run_id: "bg-2".into(),
            command: "cargo test".into(),
            reason: "bash".into(),
            created_at: 2,
        },
    ]);
    let entries = crate::notifications::collect_attention_entries(&state);
    let entry_2 = entries
        .iter()
        .find(|e| e.target_id.as_deref() == Some("req-2"))
        .expect("req-2 entry")
        .clone();
    state.focus_attention_entry(&entry_2);
    assert_eq!(
        state.plan_board_ui.selected_approval_request_id.as_deref(),
        Some("req-2")
    );
    assert!(state.decide_subagent_approval_by_id("req-2", true));
    assert_eq!(state.plan_board_ui.pending_approvals.len(), 1);
    assert_eq!(state.plan_board_ui.pending_approvals[0].request_id, "req-1");
    assert!(state.plan_board_ui.selected_approval_request_id.is_none());

    // RunFailed clears when jumping to the terminal via focus_attention_terminal.
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid_a.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("failure".into()),
            critical_class: Some("no-quiet-wins".into()),
        },
    });
    assert!(
        crate::notifications::collect_attention_entries(&state)
            .iter()
            .any(|e| e.kind == crate::notifications::AttentionKind::RunFailed
                && e.terminal_id == tid_a)
    );
    state.focus_attention_terminal(&tid_a);
    assert!(
        !crate::notifications::collect_attention_entries(&state)
            .iter()
            .any(|e| e.kind == crate::notifications::AttentionKind::RunFailed
                && e.terminal_id == tid_a)
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn preview_toolbar_private_toggle_is_per_tab_and_leaves_prefs_unchanged() {
    let data_dir = temp_dir("preview-private-toggle");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let id_other = state
        .previews
        .seed_demo_preview("proj-other", "https://example.org/", "Other");
    let proj_key = state.active_project_key();
    let id_active =
        state
            .previews
            .seed_demo_preview(&proj_key, "http://localhost:3000/", "Local App");
    state.set_right_pane(RightPane::Preview);
    let prefs_before = state.prefs.clone();

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(
        !rt.state
            .previews
            .session_by_id(&id_active)
            .unwrap()
            .state
            .private
    );
    assert!(
        !rt.state
            .previews
            .session_by_id(&id_other)
            .unwrap()
            .state
            .private
    );

    if rt.find("preview-private").is_none() {
        rt.click("preview-more-toggle");
        rt.frame(1.0 / 60.0);
    }
    rt.click("preview-private");
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .previews
            .session_by_id(&id_active)
            .unwrap()
            .state
            .private
    );
    assert!(
        !rt.state
            .previews
            .session_by_id(&id_other)
            .unwrap()
            .state
            .private
    );
    assert!(
        rt.find("preview-tab-private-badge-1").is_some()
            || rt.find("preview-tab-private-badge-0").is_some(),
        "expected Private badge in preview tab strip"
    );
    assert_eq!(rt.state.prefs, prefs_before);

    if rt.find("preview-private").is_none() {
        rt.click("preview-more-toggle");
        rt.frame(1.0 / 60.0);
    }
    rt.click("preview-private");
    rt.frame(1.0 / 60.0);
    assert!(
        !rt.state
            .previews
            .session_by_id(&id_active)
            .unwrap()
            .state
            .private
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn settings_clear_browser_data_requires_confirmation_and_wipes_temp_profile() {
    let data_dir = temp_dir("settings-clear-browser-data");
    let cache_dir = data_dir.join("preview-shots").join("cef-profiles");
    fs::create_dir_all(cache_dir.join("shared")).unwrap();
    fs::create_dir_all(cache_dir.join("p_legacy")).unwrap();
    fs::write(cache_dir.join("shared/Cookies"), vec![1u8; 2048]).unwrap();
    fs::write(cache_dir.join("p_legacy/Cookies"), vec![2u8; 1024]).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    let proj_key = state.active_project_key();
    let preview_id =
        state
            .previews
            .seed_demo_preview(&proj_key, "http://localhost:3000/", "Local App");
    let (handoff_tx, handoff_rx) = std::sync::mpsc::channel();
    state
        .pending_cli_handoffs
        .insert(preview_id, vec![(None, handoff_tx)]);
    state.project_ui.insert(
        "proj-bg".to_string(),
        crate::unsaved::ProjectUiState {
            right_pane: RightPane::Preview,
            preview_errors_open: true,
            ..Default::default()
        },
    );
    state.show_terminal = false;
    state.set_right_pane(RightPane::Preview);
    state.set_active_modal(ActiveModal::Settings);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    // Scroll the Settings body down so the Web Preview card is inside the visible viewport.
    rt.wheel_event(rune::WheelEvent::new(0.0, -300.0).at(700.0, 320.0));
    rt.frame(2.1);
    assert!(!rt.state.confirm_clear_browser_data);

    let sub_rect = rt.presented("settings-web-preview-subtitle").unwrap().0;
    let btn_rect = rt.presented("settings-clear-browser-data").unwrap().0;
    assert!(
        sub_rect[0] + sub_rect[2] <= btn_rect[0] + 0.5,
        "subtitle {sub_rect:?} overlaps Clear Browser Data button {btn_rect:?}"
    );

    rt.click("settings-clear-browser-data");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.confirm_clear_browser_data);
    assert!(cache_dir.join("shared/Cookies").exists());
    let sub_confirm = rt.presented("settings-web-preview-subtitle").unwrap().0;
    let cancel_rect = rt
        .presented("settings-clear-browser-data-cancel")
        .unwrap()
        .0;
    assert!(
        sub_confirm[0] + sub_confirm[2] <= cancel_rect[0] + 0.5,
        "subtitle {sub_confirm:?} overlaps Cancel button {cancel_rect:?}"
    );

    rt.click("settings-clear-browser-data-cancel");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.confirm_clear_browser_data);
    assert!(cache_dir.join("shared/Cookies").exists());

    rt.click("settings-clear-browser-data");
    rt.frame(1.0 / 60.0);
    rt.click("settings-clear-browser-data-confirm");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.confirm_clear_browser_data);
    assert!(!cache_dir.join("shared").exists());
    assert!(!cache_dir.join("p_legacy").exists());
    assert!(rt.state.previews.sessions().is_empty());
    assert_eq!(rt.state.right_pane, RightPane::None);
    assert!(
        rt.state.show_terminal,
        "closing Preview on Clear Browser Data must restore terminal when hidden"
    );
    let bg_ui = rt.state.project_ui.get("proj-bg").unwrap();
    assert_eq!(bg_ui.right_pane, RightPane::None);
    assert!(!bg_ui.preview_errors_open);
    let handoff_resp = handoff_rx
        .try_recv()
        .expect("pending CLI handoff must be cancelled immediately");
    assert_eq!(
        handoff_resp
            .data
            .as_ref()
            .and_then(|d| d["decision"].as_str()),
        Some("cancel")
    );
    assert!(
        rt.state
            .stacked_toasts
            .iter()
            .any(|t| t.tone == ToastTone::Success && t.message.contains("Cleared browser cookies")),
        "expected success toast, got {:?}",
        rt.state.stacked_toasts
    );

    let _ = fs::remove_dir_all(&data_dir);
}
