use std::fs;

use rune::{Key, KeyEvent, Mods};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::activity_pane::ActivityTab;
use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

fn seed_two_hunk_project(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, AppState, String) {
    let data_dir = temp_dir(&format!("block-e-data-{tag}"));
    let proj_dir = temp_dir(&format!("block-e-proj-{tag}"));
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn one() -> i32 { 1 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 3 }\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-e".into()),
            },
        },
    );
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/lib.rs".into()),
            },
        },
    );
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn one() -> i32 { 10 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 30 }\n",
    )
    .unwrap();
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/lib.rs".into()),
            },
        },
    );
    (data_dir, proj_dir, state, tid)
}

#[test]
fn timeline_state_id_readonly_editor_tab_keyboard_nav_and_moment_restore() {
    let (data_dir, proj_dir, mut state, tid) = seed_two_hunk_project("timeline");

    // Second edit produces dot #3 so we can test keyboard stepping & moment restore to dot #2.
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn one() -> i32 { 99 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 30 }\n",
    )
    .unwrap();
    state
        .timeline
        .record_disk_change(&tid, &proj_dir, "src/lib.rs");

    let events = state.timeline.events_for(&tid);
    assert_eq!(events.len(), 3);
    assert!(
        events
            .iter()
            .all(|e| e.state_id.as_deref().is_some_and(|s| s.len() == 16))
    );

    let mut rt = test_runtime_with(state);
    rt.on_key = Some(crate::handle_global_key);
    rt.frame(1.0 / 60.0);

    // Click dot #3 -> opens snapshot pane with state_id & action buttons.
    rt.click("timeline-dot-3");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("snapshot-pane").is_some());
    assert!(rt.presented("snapshot-open-editor").is_some());
    assert!(rt.presented("snapshot-restore-moment").is_some());
    assert!(rt.presented("snapshot-fork-moment").is_some());
    assert_eq!(rt.state.timeline_ui.selected_seq, Some(3));

    // Left arrow steps back to dot #2; End jumps back to dot #3.
    rt.key(KeyEvent {
        key: Key::Left,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.timeline_ui.selected_seq, Some(2));
    rt.key(KeyEvent {
        key: Key::End,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.timeline_ui.selected_seq, Some(3));
    rt.key(KeyEvent {
        key: Key::Left,
        mods: Mods::default(),
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.timeline_ui.selected_seq, Some(2));

    // Restore moment #2 -> overwrites disk v2 (99) back to v1 (10).
    rt.click("snapshot-restore-moment");
    rt.frame(1.0 / 60.0);
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("10")
    );

    // Open in Editor -> creates read-only tab that refuses mutation and save.
    rt.click("snapshot-open-editor");
    rt.frame(1.0 / 60.0);
    let tab = rt.state.editor.active_tab().expect("readonly snapshot tab");
    assert!(tab.read_only);
    assert!(tab.title.contains("(RO)"));
    assert!(rt.state.editor.active_text_edit_mut().is_none());
    rt.state.save_active_file();
    assert_eq!(
        rt.state.status_message.as_deref(),
        Some("Snapshot tab is read-only")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn review_side_by_side_alt_hunk_nav_fail_closed_revert_and_undo_restores_tracking() {
    let (data_dir, proj_dir, state, tid) = seed_two_hunk_project("review");
    let mut rt = test_runtime_with(state);
    rt.on_key = Some(crate::handle_global_key);
    rt.frame(1.0 / 60.0);

    // Open Change Review.
    rt.click("timeline-review-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("review-pane").is_some());
    assert!(rt.presented("review-mode-toggle").is_some());
    assert!(!rt.state.review_ui.side_by_side);

    // Toggle to Side-by-Side mode.
    rt.click("review-mode-toggle");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.review_ui.side_by_side);
    assert!(rt.find("review-hunk-split-0").is_some());
    assert!(rt.find("review-hunk-split-1").is_some());

    // Alt+Down / Alt+Up navigate between hunks.
    let alt = Mods {
        alt: true,
        ..Mods::default()
    };
    assert_eq!(rt.state.review_ui.active_hunk_idx, 0);
    rt.key(KeyEvent {
        key: Key::Down,
        mods: alt,
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.review_ui.active_hunk_idx, 1);
    rt.key(KeyEvent {
        key: Key::Up,
        mods: alt,
    });
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.review_ui.active_hunk_idx, 0);

    // Fail-closed revert: concurrent external edit causes SHA mismatch -> revert rejected.
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn one() -> i32 { 777 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 30 }\n",
    )
    .unwrap();
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("changed on disk"))
    );
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("777")
    );

    // Refresh hunks -> now revert succeeds & shows Undo banner.
    rt.state.refresh_review_hunks();
    rt.frame(1.0 / 60.0);
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-undo-banner").is_some());
    assert_eq!(rt.state.timeline.modified_count(&tid), 0);
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("1 }")
    );

    // Clicking Undo restores BOTH disk content AND TimelineReviewStore review hunks!
    rt.click("review-undo-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-undo-banner").is_none());
    assert!(
        fs::read_to_string(proj_dir.join("src/lib.rs"))
            .unwrap()
            .contains("777")
    );
    assert_eq!(rt.state.timeline.modified_count(&tid), 1);
    assert!(rt.find("review-hunk-0").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn activity_tabs_files_two_click_clear_and_review_open() {
    let (data_dir, proj_dir, state, tid) = seed_two_hunk_project("activity");
    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Default tab is Timeline with activity tabs strip visible.
    assert!(rt.presented("activity-tabs-bar").is_some());
    assert!(rt.presented("timeline-strip").is_some());
    assert_eq!(rt.state.activity_ui.tab, ActivityTab::Timeline);

    // Switch to Files tab -> lists modified file + Accept all + 2-click Clear.
    rt.click("activity-tab-files");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.activity_ui.tab, ActivityTab::Files);
    assert!(rt.presented("activity-files-pane").is_some());
    assert!(rt.presented("activity-file-0").is_some());
    assert!(rt.presented("activity-files-accept-all").is_some());
    assert!(rt.presented("activity-files-clear").is_some());

    // Clicking file opens Change Review directly on that file.
    rt.click("activity-file-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("review-pane").is_some());
    assert_eq!(
        rt.state.review_ui.active_path.as_deref(),
        Some("src/lib.rs")
    );

    // First click on Revert all arms confirmation without reverting.
    rt.click("activity-files-clear");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.activity_ui.confirm_clear_files);
    assert_eq!(rt.state.timeline.modified_count(&tid), 1);

    // Second click reverts modified files back to baseline on disk.
    rt.click("activity-files-clear");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.activity_ui.confirm_clear_files);
    assert_eq!(rt.state.timeline.modified_count(&tid), 0);
    assert_eq!(rt.state.right_pane, crate::app::RightPane::None);
    assert!(rt.find("review-pane").is_none());
    let reverted_disk = fs::read_to_string(proj_dir.join("src/lib.rs")).unwrap();
    assert!(reverted_disk.contains("pub fn one() -> i32 { 1 }"));
    assert!(reverted_disk.contains("pub fn three() -> i32 { 3 }"));

    // Checks, Plan & Worldlines tabs live in the terminal footer (not the global status bar).
    assert!(rt.presented("status-plan-btn").is_none());
    assert!(rt.presented("status-worldlines-btn").is_none());
    assert!(rt.presented("status-checks-btn").is_none());

    rt.click("activity-tab-checks");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("activity-checks-bar").is_some());
    rt.click("activity-tab-plan");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("activity-plan-bar").is_some());
    rt.click("activity-tab-worldlines");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("activity-worldlines-bar").is_some());

    // Global status bar hides usage for plain shells, and renders live token/cache usage for agents.
    rt.update(|s, _| {
        s.terminals.activity.apply_sidecar_event(&SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentSettings {
                model: Some("openai/gpt-5.4".into()),
                thinking_level: Some("medium".into()),
                usage: Some("tokens 12.4k in/1.8k out · cache last 94% · context ~24.2k/272k 9% · last $0.0042".into()),
                permissions: None,
            },
        });
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("status-usage").is_none());

    rt.update(|s, _| {
        if let Some(tab) = s.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: None,
                session_file: None,
            };
        }
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("status-usage").is_some());

    // Long status messages must truncate/clip inside the left cluster and never overlap session usage.
    rt.update(|s, _| {
        s.status_message = Some(format!(
            "Approved subagent bg-1 command: git ls-files {}",
            "services/fiscal-engine/application/treasury/very/long/path/".repeat(4)
        ));
    });
    // Advance clock past layout transition spring so settled rects are verified.
    rt.frame(1.0);
    rt.frame(2.0);
    let left_rect = rt.presented("status-left").expect("status-left").0;
    let msg_rect = rt.presented("status-message").expect("status-message").0;
    let usage_rect = rt.presented("status-usage").expect("status-usage").0;
    let state_rect = rt.presented("status-state").expect("status-state").0;
    assert!(
        left_rect[0] + left_rect[2] <= usage_rect[0],
        "status-left right ({}) overlapped status-usage left ({})",
        left_rect[0] + left_rect[2],
        usage_rect[0]
    );
    assert!(
        msg_rect[0] + msg_rect[2] <= usage_rect[0],
        "status-message right ({}) overlapped status-usage left ({})",
        msg_rect[0] + msg_rect[2],
        usage_rect[0]
    );
    assert!(
        usage_rect[0] + usage_rect[2] <= state_rect[0],
        "status-usage right ({}) overlapped status-state left ({})",
        usage_rect[0] + usage_rect[2],
        state_rect[0]
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn status_bar_stays_non_overlapping_at_narrow_960px_with_full_usage_and_long_message() {
    let data_dir = temp_dir("status-bar-narrow-data");
    let proj_dir = temp_dir("status-bar-narrow-proj");
    fs::write(proj_dir.join("README.md"), "# narrow status bar\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.spawn_shell(proj_dir.clone()).unwrap();
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: None,
            session_file: None,
        };
    }
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("openai/gpt-5.4".into()),
            thinking_level: Some("medium".into()),
            usage: Some(
                "tokens 1.9M in/45.6k out · cache last 98% · recent10 92% · session 94% · context ~118.4k/272k 44% · last $0.0769 · session $3.01 · summary 2 · flips 1".into(),
            ),
            permissions: None,
        },
    });
    state.status_message = Some(format!(
        "Approved subagent bg-1 command: git ls-files {}",
        "services/fiscal-engine/application/treasury/".repeat(4)
    ));

    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (960.0, 600.0),
        rune::Env {
            system_dark: true,
            scale: 2.0,
        },
    );
    rt.frame(0.0);
    rt.frame(1.0);
    rt.frame(2.0);

    let left_rect = rt.presented("status-left").expect("status-left").0;
    let msg_rect = rt.presented("status-message").expect("status-message").0;
    let usage_rect = rt.presented("status-usage").expect("status-usage").0;
    let state_rect = rt.presented("status-state").expect("status-state").0;

    assert!(
        left_rect[2] >= 180.0,
        "status-left collapsed below min_w=180 at 960px (width={})",
        left_rect[2]
    );
    assert!(
        msg_rect[0] + msg_rect[2] <= usage_rect[0],
        "status-message right ({}) overlapped status-usage left ({})",
        msg_rect[0] + msg_rect[2],
        usage_rect[0]
    );
    assert!(
        usage_rect[0] + usage_rect[2] <= state_rect[0],
        "status-usage right ({}) overlapped status-state left ({})",
        usage_rect[0] + usage_rect[2],
        state_rect[0]
    );
    assert!(
        state_rect[0] + state_rect[2] <= 960.0,
        "status-state right ({}) overflowed 960px viewport",
        state_rect[0] + state_rect[2]
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
