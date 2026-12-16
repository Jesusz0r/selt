use std::fs;

use selt_runtime::plan_board::PlanTaskState;
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn plan_board_loads_adds_toggles_dispatches_and_review_suggests_commit_message() {
    let data_dir = temp_dir("plan-ui-data");
    let proj_dir = temp_dir("plan-ui-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/auth.rs"), "pub fn login() {}\n").unwrap();
    fs::write(
        proj_dir.join("PLAN.md"),
        "- Fix token refresh in `src/auth.rs`\n- Add unit tests for `src/auth.rs` @review\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Open Plan Board via terminal footer Plan tab -> parses both tasks from PLAN.md.
    rt.click("activity-tab-plan");
    rt.frame(1.0 / 60.0);
    rt.click("activity-plan-open");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan-board-pane").is_some());
    assert!(rt.find("plan-task-0").is_some());
    assert!(rt.find("plan-task-1").is_some());
    assert_eq!(rt.state.plan_board_ui.tasks.len(), 2);

    // Add a new task via input + Add button.
    rt.update(|s, _| {
        s.plan_board_ui.new_task_input.text = "Polish docs/README.md".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("plan-add-btn");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.tasks.len(), 3);
    assert!(rt.find("plan-task-2").is_some());

    // Dispatch task 0 -> marks Active and sends prompt to terminal.
    rt.click("plan-task-dispatch-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.tasks[0].state, PlanTaskState::Active);
    assert!(
        rt.state
            .last_preview_draft
            .as_deref()
            .unwrap_or("")
            .contains("Fix token refresh")
    );

    // Toggle task 0 -> Done.
    rt.click("plan-task-toggle-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.tasks[0].state, PlanTaskState::Done);

    // Simulate a reviewed change and test `Commit Msg` + `Send to Terminal` in Change Review.
    rt.update(|s, _| {
        s.timeline.record_sidecar_event(
            Some(&proj_dir),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolStart {
                    name: "edit_file".into(),
                    path: Some("src/auth.rs".into()),
                },
            },
        );
        fs::write(
            proj_dir.join("src/auth.rs"),
            "pub fn login() { /* ok */ }\n",
        )
        .unwrap();
        s.timeline.record_sidecar_event(
            Some(&proj_dir),
            &SidecarEvent {
                terminal_id: tid.clone(),
                generation: 1,
                kind: SidecarEventKind::ToolEnd {
                    name: "edit_file".into(),
                    ok: true,
                    path: Some("src/auth.rs".into()),
                },
            },
        );
        s.open_review_for_active_terminal();
    });
    rt.frame(1.0 / 60.0);
    assert!(rt.find("review-commit").is_some());
    rt.click("review-commit");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("commit-message-modal").is_some());

    rt.click("commit-modal-send");
    rt.frame(1.0 / 60.0);
    let sent = rt.state.last_preview_draft.as_deref().unwrap_or("");
    assert!(sent.starts_with("git commit -m '"));
    assert!(sent.contains("auth.rs"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
