use std::fs;

use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn timeline_dots_snapshot_viewer_and_per_hunk_change_review_round_trip() {
    let data_dir = temp_dir("review-ui-data");
    let proj_dir = temp_dir("review-ui-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("src/lib.rs"),
        "pub fn one() -> i32 { 1 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 3 }\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"agent ready\r\n");

    // Simulate agent run touching `src/lib.rs` with two distinct hunks.
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-1".into()),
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

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Timeline strip is visible with dot #2 and `Review (1)` button.
    assert!(rt.presented("timeline-strip").is_some());
    assert!(rt.presented("timeline-dot-2").is_some());
    assert!(rt.presented("timeline-review-btn").is_some());

    // Clicking dot #2 opens the read-only snapshot pane.
    rt.click("timeline-dot-2");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("snapshot-pane").is_some());
    assert!(rt.presented("snapshot-open-current").is_some());

    // Clicking `Review (1)` switches to Change Review with 2 hunk cards.
    rt.click("timeline-review-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("review-pane").is_some());
    assert!(rt.presented("review-hunk-0").is_some());
    assert!(rt.presented("review-hunk-1").is_some());

    // Accept hunk 0 -> only 1 hunk remains.
    assert!(rt.find("review-hunk-accept-0").is_some());
    rt.click("review-hunk-accept-0");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-hunk-0").is_some());
    assert!(rt.find("review-hunk-1").is_none());

    // Revert the remaining file -> restores accepted baseline and displays Undo banner.
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-undo-banner").is_some());
    assert_eq!(
        fs::read_to_string(proj_dir.join("src/lib.rs")).unwrap(),
        "pub fn one() -> i32 { 10 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 3 }\n"
    );

    // Clicking Undo restores the pre-revert disk content.
    rt.click("review-undo-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-undo-banner").is_none());
    assert_eq!(
        fs::read_to_string(proj_dir.join("src/lib.rs")).unwrap(),
        "pub fn one() -> i32 { 10 }\npub fn two() -> i32 { 2 }\npub fn three() -> i32 { 30 }\n"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn review_diff_long_lines_scroll_horizontally_within_pane_bounds() {
    let data_dir = temp_dir("review-hscroll-data");
    let proj_dir = temp_dir("review-hscroll-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    let long_old = format!("const OLD: &str = \"{}\";\n", "a".repeat(320));
    let long_new = format!("const NEW: &str = \"{}\";\n", "b".repeat(320));
    fs::write(proj_dir.join("src/long.rs"), &long_old).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.spawn_shell(proj_dir.clone()).unwrap();

    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentStart {
                run_id: Some("run-long".into()),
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
                path: Some("src/long.rs".into()),
            },
        },
    );
    fs::write(proj_dir.join("src/long.rs"), &long_new).unwrap();
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/long.rs".into()),
            },
        },
    );

    state.open_review_for_active_terminal();
    let mut rt = test_runtime_with(state);

    let pane_rect = rt.presented("review-pane").expect("review-pane").0;
    let scroll_rect = rt
        .presented("review-hunk-scroll-0")
        .expect("unified horizontal scroll viewport")
        .0;
    assert!(
        scroll_rect[0] + scroll_rect[2] <= pane_rect[0] + pane_rect[2],
        "unified diff scroll viewport right ({}) overflowed review-pane right ({})",
        scroll_rect[0] + scroll_rect[2],
        pane_rect[0] + pane_rect[2]
    );

    // Switch to Side-by-Side split diff and verify both columns stay bounded with scroll_x.
    rt.click("review-mode-toggle");
    rt.frame(1.0 / 60.0);
    let left_rect = rt
        .presented("review-hunk-split-left-0")
        .expect("split left horizontal scroll viewport")
        .0;
    let divider_rect = rt
        .presented("review-hunk-split-divider-0")
        .expect("split center vertical divider")
        .0;
    let right_rect = rt
        .presented("review-hunk-split-right-0")
        .expect("split right horizontal scroll viewport")
        .0;
    assert!(
        divider_rect[3] >= 10.0,
        "split vertical divider collapsed to zero height (h={})",
        divider_rect[3]
    );
    assert!(
        left_rect[0] + left_rect[2] <= right_rect[0],
        "split left column ({}) overlapped split right column ({})",
        left_rect[0] + left_rect[2],
        right_rect[0]
    );
    assert!(
        right_rect[0] + right_rect[2] <= pane_rect[0] + pane_rect[2],
        "split right column ({}) overflowed review-pane ({})",
        right_rect[0] + right_rect[2],
        pane_rect[0] + pane_rect[2]
    );

    // Snapshot preview pane must also stay bounded horizontally and accept horizontal wheel scroll.
    rt.update(|s, _| {
        s.review_ui.snapshot_view = Some(crate::timeline_bar::SnapshotPreview::new(
            tid.clone(),
            1,
            Some("src/long.rs".into()),
            "write_file src/long.rs".into(),
            format!("pub const SNAP: &str = \"{}\";\n", "y".repeat(260)),
            None,
        ));
        s.review_ui.snapshot_scroll_x = 0.0;
    });
    rt.frame(1.0);
    rt.frame(2.0);
    let snap_pane_rect = rt.presented("snapshot-pane").expect("snapshot-pane").0;
    let snap_vp_rect = rt
        .presented("snapshot-lines-viewport")
        .expect("snapshot-lines-viewport")
        .0;
    assert!(
        snap_vp_rect[0] + snap_vp_rect[2] <= snap_pane_rect[0] + snap_pane_rect[2],
        "snapshot viewport ({}) overflowed snapshot-pane ({})",
        snap_vp_rect[0] + snap_vp_rect[2],
        snap_pane_rect[0] + snap_pane_rect[2]
    );
    rt.wheel_event(rune::WheelEvent::new(-120.0, 0.0).at(
        snap_vp_rect[0] + snap_vp_rect[2] * 0.5,
        snap_vp_rect[1] + snap_vp_rect[3] * 0.5,
    ));
    rt.frame(2.1);
    assert!(
        rt.state.review_ui.snapshot_scroll_x > 0.0,
        "horizontal wheel over snapshot viewport should advance snapshot_scroll_x"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn review_shares_project_scope_across_subsessions_and_preserves_diffs_on_child_close() {
    let data_dir = temp_dir("review-scope-subsession-data");
    let proj_dir = temp_dir("review-scope-subsession-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/sub.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let _tid_root = state.terminals.seed_demo_tab("root-agent", b"ready\r\n");
    let tid_child = state.terminals.seed_demo_tab("sub-agent", b"working\r\n");
    state.terminals.activate_tab(0);
    state.sync_terminal_review_scopes();

    // Child sub-session edits src/sub.rs; root sees it through the single project ReviewScope.
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid_child.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolStart {
                name: "edit_file".into(),
                path: Some("src/sub.rs".into()),
            },
        },
    );
    fs::write(proj_dir.join("src/sub.rs"), "pub fn v() -> i32 { 42 }\n").unwrap();
    state.timeline.record_sidecar_event(
        Some(&proj_dir),
        &SidecarEvent {
            terminal_id: tid_child.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/sub.rs".into()),
            },
        },
    );

    let scope = state.active_review_scope();
    assert_eq!(state.timeline.modified_count_for_scope(&scope), 1);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("right-rail-review-count").is_some());
    assert!(rt.presented("timeline-review-btn").is_some());

    // Open Review while focused on the root tab.
    rt.click("right-rail-review");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("review-pane").is_some());
    assert!(rt.presented("review-hunk-0").is_some());

    // Closing the finished child sub-session keeps the project diff intact.
    rt.update(|s, _| s.close_terminal_tab_by_index(1));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .timeline
            .modified_count_for_scope(&rt.state.active_review_scope()),
        1
    );
    assert!(rt.presented("review-pane").is_some());
    assert!(rt.presented("review-hunk-0").is_some());

    // Reverting restores disk content and clears the project review count.
    rt.click("review-revert");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        fs::read_to_string(proj_dir.join("src/sub.rs")).unwrap(),
        "pub fn v() -> i32 { 1 }\n"
    );
    assert_eq!(
        rt.state
            .timeline
            .modified_count_for_scope(&rt.state.active_review_scope()),
        0
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn review_discovers_git_working_tree_changes_and_respects_accept_until_reedited() {
    use std::process::Command;

    let data_dir = temp_dir("review-git-data");
    let proj_dir = temp_dir("review-git-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/app.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();

    let git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&proj_dir)
            .env("GIT_AUTHOR_NAME", "Selt")
            .env("GIT_AUTHOR_EMAIL", "dev@selt.local")
            .env("GIT_COMMITTER_NAME", "Selt")
            .env("GIT_COMMITTER_EMAIL", "dev@selt.local")
            .output()
            .expect("run git fixture");
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    };
    git(&["init"]);
    git(&["add", "."]);
    git(&["-c", "commit.gpgsign=false", "commit", "-m", "init"]);

    // Modify file outside Selt before opening the project.
    fs::write(proj_dir.join("src/app.rs"), "pub fn v() -> i32 { 7 }\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let scope = state.active_review_scope();
    assert_eq!(state.timeline.modified_count_for_scope(&scope), 1);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("right-rail-review-count").is_some());

    // Open Review and accept the file; refreshing Git status must keep it hidden.
    rt.click("right-rail-review");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("review-hunk-0").is_some());
    rt.click("review-accept");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state
            .timeline
            .modified_count_for_scope(&rt.state.active_review_scope()),
        0
    );
    rt.update(|s, _| s.refresh_git_review_status());
    assert_eq!(
        rt.state
            .timeline
            .modified_count_for_scope(&rt.state.active_review_scope()),
        0
    );

    // Editing the file again immediately re-surfaces it in Review.
    fs::write(proj_dir.join("src/app.rs"), "pub fn v() -> i32 { 99 }\n").unwrap();
    rt.update(|s, _| s.refresh_git_review_status());
    assert_eq!(
        rt.state
            .timeline
            .modified_count_for_scope(&rt.state.active_review_scope()),
        1
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
