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
    assert_eq!(
        rt.state.status_message.as_deref(),
        Some("Accepted hunk in src/lib.rs"),
    );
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
