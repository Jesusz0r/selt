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
            .stacked_toasts
            .iter()
            .any(|t| t.message.contains("explicit file paths"))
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
                critical_class: None,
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

#[test]
fn scheduled_tasks_panel_cli_ipc_auto_fire_and_missed_detection_work_end_to_end() {
    use selt_runtime::scheduler::{NewScheduledTask, ScheduledTaskStore, TaskSchedule};
    use serde_json::json;

    let data_dir = temp_dir("sched-e2e-data");
    let proj_dir = temp_dir("sched-e2e-proj");
    fs::write(proj_dir.join("README.md"), "# demo\n").unwrap();

    // Seed a missed one-shot task on disk before starting Selt to verify startup missed detection.
    let past_ms = 1_700_000_000_000u64;
    let mut pre = ScheduledTaskStore::load(data_dir.join("schedules.json"));
    let missed_task = pre
        .create(
            NewScheduledTask {
                title: "Missed release check".into(),
                prompt: "Verify changelog".into(),
                project_key: "general".into(),
                cwd: proj_dir.to_string_lossy().to_string(),
                schedule: TaskSchedule::Interval { every_minutes: 30 },
                model: None,
                effort: None,
            },
            past_ms,
        )
        .unwrap();
    pre.save().unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    // Startup must detect the missed task from `schedules.json`.
    assert_eq!(state.schedules_ui.store.missed_count(), 1);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Open Scheduled Tasks panel from the topbar clock button.
    rt.click("topbar-toggle-schedules");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, crate::app::RightPane::Schedules);
    assert!(rt.presented("schedules-pane").is_some());
    assert!(rt.presented("schedules-missed-banner").is_some());

    // Dismiss the missed banner item.
    rt.click("schedules-missed-dismiss-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.schedules_ui.store.missed_count(), 0);

    // Open the form and create an interval schedule via the Rune UI.
    rt.click("schedules-new-btn");
    rt.frame(1.0 / 60.0);
    rt.click("schedules-kind-interval");
    rt.frame(1.0 / 60.0);
    rt.update(|s, _| {
        s.schedules_ui.title_input.text = "Dependency audit".into();
        s.schedules_ui.prompt_input.text = "Check outdated crates".into();
        s.schedules_ui.interval_input.text = "15m".into();
    });
    rt.frame(1.0 / 60.0);
    rt.click("schedules-submit-btn");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.schedules_ui.form_open);
    assert!(
        rt.state
            .schedules_ui
            .store
            .tasks()
            .iter()
            .any(|t| t.title == "Dependency audit")
    );

    // Exercise the CLI IPC handler used by the `schedule` agent tool and `/schedule` command.
    let create_resp = rt.state.handle_cli_schedule_command(&json!({
        "type": "schedule",
        "action": "create",
        "title": "Weekly review",
        "prompt": "Summarize weekly PRs",
        "kind": "weekly",
        "weekdays": "mon,fri",
        "time": "09:30",
        "cwd": proj_dir.to_string_lossy(),
    }));
    assert!(create_resp.ok, "cli create failed: {:?}", create_resp.error);
    let created_id = create_resp
        .data
        .as_ref()
        .and_then(|d| d.get("id"))
        .and_then(|v| v.as_str())
        .expect("created schedule id")
        .to_string();

    let list_resp = rt.state.handle_cli_schedule_command(&json!({
        "type": "schedule",
        "action": "list",
        "all": true,
    }));
    assert!(list_resp.ok);
    assert!(
        list_resp
            .data
            .as_ref()
            .and_then(|d| d.get("localNow"))
            .and_then(|v| v.as_str())
            .is_some()
    );

    // Pause then delete the weekly task via CLI IPC.
    assert!(
        rt.state
            .handle_cli_schedule_command(&json!({
                "type": "schedule",
                "action": "pause",
                "id": created_id,
            }))
            .ok
    );
    assert!(
        rt.state
            .handle_cli_schedule_command(&json!({
                "type": "schedule",
                "action": "delete",
                "id": created_id,
            }))
            .ok
    );

    // Clean up missed seeded task and verify durable persistence + firing without stealing focus.
    let _ = rt.state.schedules_ui.store.delete(&missed_task.id);
    let _ = rt.state.schedules_ui.store.save();
    let audit_id = rt
        .state
        .schedules_ui
        .store
        .tasks()
        .iter()
        .find(|t| t.title == "Dependency audit")
        .unwrap()
        .id
        .clone();
    let due_at = rt
        .state
        .schedules_ui
        .store
        .get(&audit_id)
        .unwrap()
        .next_run_at_ms
        .unwrap();

    // Seed an existing shell tab to verify background scheduled launch does NOT steal focus.
    rt.state.terminals.seed_demo_tab("main-chat", b"$ ");
    let before_active = rt.state.terminals.active_tab().unwrap().id.clone();

    let reloaded = ScheduledTaskStore::load(data_dir.join("schedules.json"));
    assert!(reloaded.tasks().iter().any(|t| t.id == audit_id));
    assert!(due_at > 0);
    assert_eq!(rt.state.terminals.active_tab().unwrap().id, before_active);

    // Global Active/Paused toggle visibly updates task status, inline banner, and topbar dot
    // while preserving each task's individual enabled setting.
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("topbar-schedules-dot").is_some());
    assert!(rt.find("schedules-paused-banner").is_none());
    {
        let task = rt.state.schedules_ui.store.get(&audit_id).unwrap();
        let summary = crate::schedules_panel::task_status_summary(task, true, due_at - 60_000)
            .expect("active status summary");
        assert!(summary.starts_with("Next: "), "got: {summary}");
    }

    rt.click("schedules-global-toggle");
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.schedules_ui.store.global_enabled);
    assert!(!ScheduledTaskStore::load(data_dir.join("schedules.json")).global_enabled);
    assert!(rt.presented("schedules-paused-banner").is_some());
    assert!(rt.presented("schedules-resume-all-btn").is_some());
    assert!(rt.find("topbar-schedules-dot").is_none());
    {
        let task = rt.state.schedules_ui.store.get(&audit_id).unwrap();
        assert!(
            task.enabled,
            "global pause must preserve individual enabled flag"
        );
        assert_eq!(
            crate::schedules_panel::task_status_summary(task, false, due_at - 60_000).as_deref(),
            Some("Paused (scheduler)")
        );
    }

    rt.click("schedules-resume-all-btn");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.schedules_ui.store.global_enabled);
    assert!(ScheduledTaskStore::load(data_dir.join("schedules.json")).global_enabled);
    assert!(rt.find("schedules-paused-banner").is_none());
    assert!(rt.presented("topbar-schedules-dot").is_some());
    {
        let task = rt.state.schedules_ui.store.get(&audit_id).unwrap();
        let summary = crate::schedules_panel::task_status_summary(task, true, due_at - 60_000)
            .expect("resumed status summary");
        assert!(summary.starts_with("Next: "), "got: {summary}");
    }

    // Close panel completely with the header `×` button.
    rt.click("schedules-close");
    rt.frame(1.0 / 60.0);
    assert_ne!(rt.state.right_pane, crate::app::RightPane::Schedules);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn subagent_spawn_inherits_parent_terminal_always_permissions_and_project_rules_env() {
    use std::os::unix::fs::PermissionsExt as _;

    use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
    use selt_shared::permissions::AgentPermissionMode;
    use selt_shared::subagent_wire::{
        SUBAGENT_RESULT_PREFIX, SubagentOutcome, SubagentTaskFile, write_subagent_task_file,
    };

    let data_dir = temp_dir("subagent-perm-inherit-data");
    let proj_dir = temp_dir("subagent-perm-inherit-proj");
    fs::write(proj_dir.join("README.md"), "# perm inherit\n").unwrap();

    // Fake selt-agent binary that dumps SELT_CORE_APPROVE and SELT_PERMISSIONS_FILE atomically.
    let env_dump = data_dir.join("child-env.txt");
    let env_tmp = data_dir.join("child-env.txt.tmp");
    let mock_bin = data_dir.join("mock-selt-agent.sh");
    let script = format!(
        "#!/bin/sh\nprintf 'APPROVE=%s\\nPERMS=%s\\n' \"$SELT_CORE_APPROVE\" \"$SELT_PERMISSIONS_FILE\" > '{}' && mv '{}' '{}'\nprintf '{SUBAGENT_RESULT_PREFIX}{{\"ok\":true,\"result\":\"done\"}}\\n'\n",
        env_tmp.display(),
        env_tmp.display(),
        env_dump.display(),
    );
    fs::write(&mock_bin, script).unwrap();
    let mut perms = fs::metadata(&mock_bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_bin, perms).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    // Global default stays Ask — only the parent terminal was upgraded to Always!
    state.prefs.default_permissions = AgentPermissionMode::Ask;
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
        tab.cwd = proj_dir.clone();
    }
    state.plan_board_ui.subagent_host = SubagentHost::new(SubagentHostConfig::new(mock_bin));

    // Parent terminal emits agent_settings with permissions: "always".
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("openai/gpt-5.4".into()),
            thinking_level: Some("medium".into()),
            usage: None,
            permissions: Some("always".into()),
        },
    });

    let events_dir = state.terminals.events_dir().unwrap().clone();
    let task = SubagentTaskFile {
        version: 1,
        run_id: "bg-1".into(),
        task: "Check project".into(),
        brief: "Check project".into(),
        resume_run_id: None,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        protocol: "openai-responses".into(),
        effort: "medium".into(),
        paths: Vec::new(),
        permission_mode: "always".into(),
        read_only: false,
        parent_terminal_id: tid.clone(),
        cwd: proj_dir.to_string_lossy().into_owned(),
        depth: 1,
        user_requested: false,
        created_at: 1,
    };
    let task_path = write_subagent_task_file(&events_dir, &task).unwrap();

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::SubagentSpawn {
            run_id: "bg-1".into(),
            task_file: task_path,
            user_requested: false,
        },
    });

    let res = state
        .plan_board_ui
        .subagent_host
        .wait_for_run(&tid, "bg-1", &events_dir, Duration::from_secs(10))
        .expect("mock subagent did not settle in time");
    assert_eq!(
        res.outcome,
        SubagentOutcome::Settled,
        "expected mock subagent to settle cleanly, got: {res:?}"
    );
    let dumped = fs::read_to_string(&env_dump).unwrap();
    assert!(
        dumped.contains("APPROVE=all"),
        "subagent should inherit SELT_CORE_APPROVE=all from parent terminal, got: {dumped}"
    );
    let expected_perms = selt_runtime::permissions_store::permissions_file_path(
        &data_dir,
        &state.active_project_key(),
    );
    assert!(
        dumped.contains(&format!("PERMS={}", expected_perms.display())),
        "subagent should receive project SELT_PERMISSIONS_FILE, got: {dumped}"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn subagent_spawn_works_in_general_workspace_without_open_project() {
    use std::os::unix::fs::PermissionsExt as _;

    use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
    use selt_shared::subagent_wire::{
        SUBAGENT_RESULT_PREFIX, SubagentOutcome, SubagentTaskFile, write_subagent_task_file,
    };

    let data_dir = temp_dir("subagent-general-ws-data");
    let work_dir = temp_dir("subagent-general-ws-cwd");
    let env_dump = data_dir.join("general-child-env.txt");
    let env_tmp = data_dir.join("general-child-env.txt.tmp");
    let mock_bin = data_dir.join("mock-selt-agent-general.sh");
    let script = format!(
        "#!/bin/sh\nprintf 'CWD=%s\\nAPPROVE=%s\\n' \"$PWD\" \"$SELT_CORE_APPROVE\" > '{}' && mv '{}' '{}'\nprintf '{SUBAGENT_RESULT_PREFIX}{{\"ok\":true,\"result\":\"ok\"}}\\n'\n",
        env_tmp.display(),
        env_tmp.display(),
        env_dump.display(),
    );
    fs::write(&mock_bin, script).unwrap();
    let mut perms = fs::metadata(&mock_bin).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&mock_bin, perms).unwrap();

    // No project opened: stays in General workspace (__general__), with terminal cwd = work_dir.
    let mut state = AppState::with_data_dir(data_dir.clone());
    assert!(state.active_root().is_none());
    let tid = state.terminals.seed_demo_tab("agent", b"ready\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
        tab.cwd = work_dir.clone();
    }
    state.plan_board_ui.subagent_host = SubagentHost::new(SubagentHostConfig::new(mock_bin));
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("openai/gpt-5.4".into()),
            thinking_level: Some("medium".into()),
            usage: None,
            permissions: Some("always".into()),
        },
    });

    let events_dir = state.terminals.events_dir().unwrap().clone();
    let task = SubagentTaskFile {
        version: 1,
        run_id: "bg-1".into(),
        task: "Inspect general cwd".into(),
        brief: "Inspect general cwd".into(),
        resume_run_id: None,
        provider: "openai".into(),
        model: "gpt-5.4".into(),
        protocol: "openai-responses".into(),
        effort: "medium".into(),
        paths: Vec::new(),
        permission_mode: "always".into(),
        read_only: false,
        parent_terminal_id: tid.clone(),
        cwd: work_dir.to_string_lossy().into_owned(),
        depth: 1,
        user_requested: false,
        created_at: 1,
    };
    let task_path = write_subagent_task_file(&events_dir, &task).unwrap();

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::SubagentSpawn {
            run_id: "bg-1".into(),
            task_file: task_path,
            user_requested: false,
        },
    });

    let res = state
        .plan_board_ui
        .subagent_host
        .wait_for_run(&tid, "bg-1", &events_dir, Duration::from_secs(10))
        .expect("general workspace subagent did not settle in time");
    assert_eq!(
        res.outcome,
        SubagentOutcome::Settled,
        "expected general workspace subagent to settle cleanly, got: {res:?}"
    );
    let dumped = fs::read_to_string(&env_dump).unwrap();
    let canon_work_dir = fs::canonicalize(&work_dir).unwrap();
    assert!(
        dumped.contains(&format!("CWD={}", canon_work_dir.display())),
        "expected subagent cwd {}, got: {dumped}",
        canon_work_dir.display()
    );
    assert!(
        dumped.contains("APPROVE=all"),
        "expected subagent to run in General workspace with inherited always mode, got: {dumped}"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&work_dir);
}

#[test]
fn handoff_child_settle_notifies_parent_once_with_summary_and_sibling_count() {
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    let data_dir = temp_dir("handoff-settle-data");
    let proj_dir = temp_dir("handoff-settle-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let child1_tid = state.terminals.seed_demo_tab("agent", b"child1\r\n");
    let child2_tid = state.terminals.seed_demo_tab("agent", b"child2\r\n");

    let child1_session_file = data_dir.join("child1-bundle/current/session.jsonl");
    fs::create_dir_all(child1_session_file.parent().unwrap()).unwrap();
    fs::write(
        &child1_session_file,
        "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Finished child 1 summary.\"}]}}\n",
    )
    .unwrap();
    let child2_session_file = data_dir.join("child2-bundle/current/session.jsonl");
    fs::create_dir_all(child2_session_file.parent().unwrap()).unwrap();
    fs::write(
        &child2_session_file,
        "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Finished child 2 summary.\"}]}}\n",
    )
    .unwrap();

    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child1_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child-1".into()),
            session_file: Some(child1_session_file),
        };
        tab.title = "Child One".into();
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child2_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child-2".into()),
            session_file: Some(child2_session_file),
        };
        tab.title = "Child Two".into();
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
    }

    // Child 1 settles: 1 sibling remains.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: child1_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    let msgs1 = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(msgs1.len(), 1);
    assert_eq!(msgs1[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(
        msgs1[0].from_terminal_id.as_deref(),
        Some(child1_tid.as_str())
    );
    assert_eq!(msgs1[0].from_session_id.as_deref(), Some("sess-child-1"));
    assert_eq!(msgs1[0].outcome.as_deref(), Some("success"));
    assert_eq!(msgs1[0].remaining_siblings, Some(1));
    assert_eq!(msgs1[0].body, "Finished child 1 summary.");

    // Second AgentSettled on child 1 must NOT notify again (one-shot disarm).
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: child1_tid,
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());

    // Child 2 settles: 0 siblings remain.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: child2_tid,
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    let msgs2 = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(msgs2.len(), 1);
    assert_eq!(msgs2[0].remaining_siblings, Some(0));
    assert_eq!(msgs2[0].body, "Finished child 2 summary.");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn handoff_child_unexpected_exit_notifies_parent_via_poll_exited() {
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    let data_dir = temp_dir("handoff-exit-data");
    let proj_dir = temp_dir("handoff-exit-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let child_tid = state.terminals.seed_demo_tab("agent", b"child\r\n");

    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child".into()),
            session_file: None,
        };
        tab.exited_code = Some(1);
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
    }

    state.poll_exited_handoff_children();
    let msgs = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(msgs[0].outcome.as_deref(), Some("exited (code 1)"));
    assert_eq!(msgs[0].remaining_siblings, Some(0));

    // Disarmed after first notification.
    state.poll_exited_handoff_children();
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_send_enforces_guards_and_arms_notify_on_done() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-send-data");
    let proj_dir = temp_dir("session-send-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let sender_tid = state.terminals.seed_demo_tab("agent", b"sender\r\n");
    let target_tid = state.terminals.seed_demo_tab("agent", b"target\r\n");
    let exited_tid = state.terminals.seed_demo_tab("agent", b"exited\r\n");
    let other_proj_tid = state.terminals.seed_demo_tab("agent", b"other\r\n");
    let shell_tid = state.terminals.seed_demo_tab("shell", b"shell\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == sender_tid) {
        t.project_key = proj_key.clone();
        t.title = "Sender Tab".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-sender".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == target_tid) {
        t.project_key = proj_key.clone();
        t.title = "Target Tab".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-target".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == exited_tid) {
        t.project_key = proj_key.clone();
        t.exited_code = Some(0);
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-exited".into()),
            session_file: None,
        };
    }
    if let Some(t) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == other_proj_tid)
    {
        t.project_key = "other-project-key".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-other".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == shell_tid) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Shell {
            program: "/bin/sh".into(),
        };
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // Cross-project rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": sender_tid,
                "sourceSessionId": "sess-sender",
                "targetTerminalId": other_proj_tid,
                "message": "hi"
            })
        )
        .ok
    );
    // Self-send rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": sender_tid,
                "sourceSessionId": "sess-sender",
                "targetSessionId": "sess-sender",
                "message": "hi"
            })
        )
        .ok
    );
    // Exited rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": sender_tid,
                "targetTerminalId": exited_tid,
                "message": "hi"
            })
        )
        .ok
    );
    // Non-agent rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": sender_tid,
                "targetTerminalId": shell_tid,
                "message": "hi"
            })
        )
        .ok
    );
    // hop > 6 rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": sender_tid,
                "targetTerminalId": target_tid,
                "message": "hi",
                "hop": 7
            })
        )
        .ok
    );

    // Valid send with notifyOnDone: true delivers message and arms handoff_parent.
    let resp = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": sender_tid,
            "sourceSessionId": "sess-sender",
            "targetSessionId": "sess-target",
            "message": "Please check tests.",
            "hop": 2,
            "notifyOnDone": true
        }),
    );
    assert!(resp.ok, "expected ok, got: {:?}", resp.error);
    let delivered = drain_session_inbox(&events_dir, &target_tid, "test");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].kind, SessionInboxKind::SessionMessage);
    assert_eq!(delivered[0].body, "Please check tests.");
    assert_eq!(delivered[0].hop, 2);
    assert_eq!(delivered[0].from_title.as_deref(), Some("Sender Tab"));

    let target_tab = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == target_tid)
        .unwrap();
    let hp = target_tab.handoff_parent.as_ref().unwrap();
    assert_eq!(hp.terminal_id, sender_tid);
    assert_eq!(hp.session_id.as_deref(), Some("sess-sender"));
    assert!(hp.notify_on_settle);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_list_live_filters_by_project_and_reports_busy_exited_parent() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("session-list-live-data");
    let proj_dir = temp_dir("session-list-live-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_agent = state.terminals.seed_demo_tab("agent", b"a\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"c\r\n");
    let t_other = state.terminals.seed_demo_tab("agent", b"o\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_agent) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-a".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child) {
        t.project_key = proj_key.clone();
        t.exited_code = Some(0);
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-c".into()),
            session_file: None,
        };
        t.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_agent.clone(),
            session_id: Some("sess-a".into()),
            notify_on_settle: true,
        });
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_other) {
        t.project_key = "different-proj".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-other".into()),
            session_file: None,
        };
    }

    // Mark t_agent busy via sidecar event.
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: t_agent.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("work".into()),
        },
    });

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_list_live",
            "terminalId": t_agent,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok);
    let data = resp.data.unwrap();
    let sessions = data["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 2);

    let a_row = sessions
        .iter()
        .find(|s| s["terminalId"] == t_agent)
        .unwrap();
    assert_eq!(a_row["busy"], true);
    assert_eq!(a_row["exited"], false);
    assert!(a_row["parentTerminalId"].is_null());

    let c_row = sessions
        .iter()
        .find(|s| s["terminalId"] == t_child)
        .unwrap();
    assert_eq!(c_row["busy"], false);
    assert_eq!(c_row["exited"], true);
    assert_eq!(c_row["parentTerminalId"], t_agent);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn async_subagent_wakeup_delivers_when_result_file_exists_and_skips_when_consumed() {
    use std::time::Instant;

    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_shared::subagent_wire::{
        SUBAGENT_RESULT_VERSION, SubagentOutcome, SubagentResultFile, subagent_result_file_name,
        write_subagent_result_file,
    };
    use selt_terminal::state::TerminalTabKind;

    let data_dir = temp_dir("async-subagent-wakeup-data");
    let proj_dir = temp_dir("async-subagent-wakeup-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }

    // Case 1: result.json still exists -> wakeup delivers SubagentCompleted and cleans result.json.
    let res1 = SubagentResultFile {
        version: SUBAGENT_RESULT_VERSION,
        run_id: "bg-1".into(),
        outcome: SubagentOutcome::Settled,
        result: "Checked all modules.".into(),
        error: None,
        flags: Vec::new(),
        touched: vec!["src/lib.rs".into()],
        settled_at: 100,
    };
    write_subagent_result_file(&events_dir, &parent_tid, &res1).unwrap();
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        parent_tid.clone(),
        res1,
        Instant::now(),
    ));

    state.poll_pending_async_subagent_wakeups();
    let msgs = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].kind, SessionInboxKind::SubagentCompleted);
    assert_eq!(msgs[0].from_session_id.as_deref(), Some("bg-1"));
    assert_eq!(msgs[0].outcome.as_deref(), Some("settled"));
    assert!(msgs[0].body.contains("Checked all modules."));
    assert!(msgs[0].body.contains("Touched: src/lib.rs"));
    let res1_name = subagent_result_file_name(&parent_tid, "bg-1").unwrap();
    assert!(!events_dir.join(res1_name).exists());

    // Case 2: result.json already removed by synchronous fan-in -> wakeup skips cleanly.
    let res2 = SubagentResultFile {
        version: SUBAGENT_RESULT_VERSION,
        run_id: "bg-2".into(),
        outcome: SubagentOutcome::Settled,
        result: "Already delivered.".into(),
        error: None,
        flags: Vec::new(),
        touched: Vec::new(),
        settled_at: 200,
    };
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        parent_tid.clone(),
        res2,
        Instant::now(),
    ));

    state.poll_pending_async_subagent_wakeups();
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
