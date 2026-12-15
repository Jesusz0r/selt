use std::fs;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use selt_runtime::plan_board::{PlanTask, PlanTaskSource, PlanTaskState};
use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
use selt_runtime::subagent_host::{
    SubagentHost, append_owner_mailbox, collect_child_touched_paths,
};
use selt_shared::subagent_approval::{
    SubagentApprovalRequest, poll_approval_response, write_approval_request,
};
use selt_shared::subagent_wire::subagent_live_file_name;

use crate::app::AppState;
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn plan_sidecar_extraction_merges_github_tasks_and_enforces_review_and_batch_dispatch() {
    let data_dir = temp_dir("block-f-plan-data");
    let proj_dir = temp_dir("block-f-plan-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(proj_dir.join("src/b.rs"), "pub fn b() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");

    // Pre-existing external GitHub task must survive `/plan` replacement.
    state.plan_board_ui.tasks.push(PlanTask {
        text: "GitHub #42: update `src/b.rs`".into(),
        paths: vec!["src/b.rs".into()],
        state: PlanTaskState::Pending,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: Some(PlanTaskSource {
            kind: "github".into(),
            ref_id: "org/repo#42".into(),
            url: "https://github.com/org/repo/issues/42".into(),
        }),
        dispatch_result: None,
    });

    // Simulate `/plan` sidecar event with a normal task + a `@review` task without paths.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::Plan {
            text: "## Plan\n- Refactor `src/a.rs`\n- Audit everything @review\n".into(),
        },
    });
    assert_eq!(state.plan_board_ui.source_file.as_deref(), Some("/plan"));
    assert_eq!(state.plan_board_ui.tasks.len(), 3);
    assert!(
        state
            .plan_board_ui
            .tasks
            .iter()
            .any(|t| t.text.contains("GitHub #42"))
    );

    let mut rt = test_runtime_with(state);
    rt.state.open_plan_board_panel();
    rt.frame(1.0 / 60.0);

    // `@review` without explicit file paths is refused fail-closed.
    rt.click("plan-task-dispatch-1");
    rt.frame(1.0 / 60.0);
    assert!(
        rt.state
            .status_message
            .as_deref()
            .is_some_and(|m| m.contains("explicit file paths"))
    );

    // `Dispatch Batch` dispatches non-overlapping tasks (`src/a.rs` + `src/b.rs`) at once.
    rt.click("plan-dispatch-batch-btn");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.workers.len(), 2);
    assert_eq!(rt.state.plan_board_ui.tasks[0].state, PlanTaskState::Active);
    assert_eq!(rt.state.plan_board_ui.tasks[2].state, PlanTaskState::Active);

    // Tool edits on `src/a.rs` + `agent_settled` settle worker -> task records `Completed`,
    // staying Pending until Verify passes!
    rt.update(|s, _| {
        s.handle_sidecar_workflow_event(&SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::ToolEnd {
                name: "edit_file".into(),
                ok: true,
                path: Some("src/a.rs".into()),
            },
        });
        s.handle_sidecar_workflow_event(&SidecarEvent {
            terminal_id: tid.clone(),
            generation: 1,
            kind: SidecarEventKind::AgentSettled {
                outcome: Some("success".into()),
            },
        });
    });
    assert!(rt.state.plan_board_ui.workers.is_empty());
    assert_eq!(
        rt.state.plan_board_ui.tasks[0]
            .dispatch_result
            .as_ref()
            .map(|r| r.outcome),
        Some(selt_runtime::plan_board::DispatchOutcome::Completed)
    );
    assert_eq!(
        rt.state.plan_board_ui.tasks[0].state,
        PlanTaskState::Pending
    );

    // Verify passing triggers `finalize_plan_tasks` -> task 0 advances to Done!
    rt.update(|s, _| {
        let _ = s
            .verify
            .start_verify(&tid, 1, proj_dir.clone(), Some("true"), false);
    });
    for _ in 0..40 {
        if rt.state.verify.poll() {
            rt.state.finalize_plan_after_verify(&tid);
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(rt.state.plan_board_ui.tasks[0].state, PlanTaskState::Done);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn approval_relay_ui_scheduler_triggers_and_host_mailbox_helpers_work() {
    let data_dir = temp_dir("block-f-relay-data");
    let proj_dir = temp_dir("block-f-relay-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/app.rs"), "fn main() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    let events_dir = state.terminals.events_dir().cloned().unwrap();
    fs::create_dir_all(&events_dir).unwrap();

    // Verify stale marker sweep, child touched extraction, and owner mailbox note.
    let live_marker = subagent_live_file_name("term-1", "bg-9").unwrap();
    fs::write(events_dir.join(live_marker), "1").unwrap();
    assert_eq!(SubagentHost::sweep_stale_markers(&events_dir), 1);
    fs::write(
        events_dir.join("term-1-bg-1.jsonl"),
        "{\"type\":\"tool_end\",\"name\":\"edit_file\",\"ok\":true,\"path\":\"src/app.rs\"}\n",
    )
    .unwrap();
    assert_eq!(
        collect_child_touched_paths(&events_dir, "term-1-bg-1"),
        vec!["src/app.rs".to_string()]
    );
    append_owner_mailbox(
        &events_dir,
        &tid,
        "[subagent bg-1 settled] touched: src/app.rs",
    )
    .unwrap();
    assert!(
        fs::read_to_string(events_dir.join(format!("mailbox-{tid}.txt")))
            .unwrap()
            .contains("bg-1 settled")
    );

    // Stage a pending child approval request and verify Activity Pane Approve button resolves it.
    write_approval_request(
        &events_dir,
        &SubagentApprovalRequest {
            request_id: "req-42".into(),
            parent_terminal_id: tid.clone(),
            run_id: "bg-1".into(),
            command: "cargo test".into(),
            reason: "bash requires approval".into(),
            created_at: 100,
        },
    )
    .unwrap();

    // Add a scheduled task (`@every 10m`) and verify scheduler firing + pause toggle.
    state.plan_board_ui.new_task_input.text = "Check `src/app.rs` @every 10m".into();
    state.add_plan_board_task();
    assert_eq!(state.plan_board_ui.scheduler.scheduled_count(), 1);

    let mut rt = test_runtime_with(state);
    rt.state.poll_block_f_workflows();
    rt.frame(1.0 / 60.0);

    assert!(rt.presented("activity-subagent-approval").is_some());
    rt.click("activity-subagent-approve");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.plan_board_ui.pending_approvals.is_empty());

    let cancel = AtomicBool::new(false);
    assert_eq!(
        poll_approval_response(
            &events_dir,
            &tid,
            "bg-1",
            "req-42",
            Duration::from_millis(200),
            &cancel,
        ),
        Some(true)
    );

    // Schedule fires once 10m has elapsed.
    let fired = rt
        .state
        .poll_scheduled_plan_tasks_at(u64::MAX / 2, 10, 0, 20261215);
    assert_eq!(fired, 1);
    assert_eq!(rt.state.plan_board_ui.tasks[0].state, PlanTaskState::Active);

    // Toggle schedules pause via Plan Board header button.
    rt.state.open_plan_board_panel();
    rt.frame(1.0 / 60.0);
    rt.click("plan-schedules-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.plan_board_ui.scheduler.enabled);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
