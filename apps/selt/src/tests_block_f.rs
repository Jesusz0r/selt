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
        id: None,
        text: "GitHub #42: update `src/b.rs`".into(),
        paths: vec!["src/b.rs".into()],
        depends_on: Vec::new(),
        invariants: Vec::new(),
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
        owner_terminal_id: None,
        owner_session_id: None,
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: None,
        review_round: 0,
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
        collect_child_touched_paths(&events_dir, "term-1-bg-1", None),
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

    // Open Scheduled Tasks panel from the right rail clock button.
    rt.click("right-rail-schedules");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.right_pane, crate::app::RightPane::Schedules);
    assert!(rt.presented("schedules-pane").is_some());
    assert!(rt.find("schedules-missed-banner").is_none());

    // Switch to All projects, filter to Missed, and dismiss the inline missed item.
    rt.click("schedules-scope-all");
    rt.frame(1.0 / 60.0);
    rt.click("schedules-filter-missed");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("schedules-card-0").is_some());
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

    // Global Active/Paused toggle visibly updates task status, inline banner, and right-rail dot
    // while preserving each task's individual enabled setting.
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("right-rail-schedules-dot").is_some());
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
    assert!(rt.find("right-rail-schedules-dot").is_none());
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
    assert!(rt.presented("right-rail-schedules-dot").is_some());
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
            usage_totals: None,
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
            usage_totals: None,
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

    // Valid send with notifyOnDone: true delivers message and arms settle_waiters
    // without hijacking handoff_parent.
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
    assert!(
        target_tab.handoff_parent.is_none(),
        "peer notify_on_done must not hijack handoff_parent"
    );
    assert_eq!(target_tab.settle_waiters.len(), 1);
    assert_eq!(target_tab.settle_waiters[0].terminal_id, sender_tid);
    assert_eq!(
        target_tab.settle_waiters[0].session_id.as_deref(),
        Some("sess-sender")
    );
    assert!(target_tab.settle_waiters[0].notify_on_settle);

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
    assert_eq!(c_row["status"], "exited");
    assert_eq!(c_row["parentTerminalId"], t_agent);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_list_live_and_search_enforce_worldline_isolation_and_secret_redaction() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{
        BoardSessionEntry, BoardSessionStatus, PlanTask, PlanTaskState,
    };
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-ipc-sec-data");
    let proj_dir = temp_dir("session-ipc-sec-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let secret_val = "sk-live-secret-token-987654321";
    let _ = state
        .secret_vault
        .store("API_KEY", "test", secret_val, 1_000);

    let t_worker = state.terminals.seed_demo_tab("agent", b"w\r\n");
    let t_done_owner = state.terminals.seed_demo_tab("agent", b"d\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-w".into()),
            session_file: None,
        };
        t.active_subagent_ids.insert(format!("sub-{secret_val}"));
    }
    if let Some(t) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == t_done_owner)
    {
        t.project_key = proj_key.clone();
        t.exited_code = Some(0);
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-d".into()),
            session_file: None,
        };
        t.active_subagent_ids.insert("ghost-sub".into());
    }
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: t_worker.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-w".into()),
        title: "Worker".into(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::StandBy,
        messageable: true,
        waiting_on_tasks: vec!["T2".into()],
    });
    // Non-blocked active task precedes blocked task: blocked_reason must still win.
    state.plan_board_ui.tasks.push(PlanTask {
        text: "Earlier active task".into(),
        paths: Vec::new(),
        state: PlanTaskState::Active,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: Some(t_worker.clone()),
        owner_session_id: Some("sess-w".into()),
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: None,
        id: Some("T0".into()),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        review_round: 0,
    });
    state.plan_board_ui.tasks.push(PlanTask {
        text: format!("Review auth with {secret_val}"),
        paths: vec!["src/auth.rs".into()],
        state: PlanTaskState::Review,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: Some(t_worker.clone()),
        owner_session_id: Some("sess-w".into()),
        reviewer_terminal_id: Some(t_worker.clone()),
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: Some(format!("blocked by {secret_val}")),
        id: Some("T1".into()),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        review_round: 2,
    });
    // Done task with stale blocked_reason must NOT mark its owner blocked.
    state.plan_board_ui.tasks.push(PlanTask {
        text: "Finished task".into(),
        paths: Vec::new(),
        state: PlanTaskState::Done,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: Some(t_done_owner.clone()),
        owner_session_id: Some("sess-d".into()),
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: Some("old blocker".into()),
        id: Some("T3".into()),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        review_round: 0,
    });

    // Worldline callers are rejected by both session_list_live and session_search.
    let (tx_wl_list, rx_wl_list) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "session_list_live", "worldlineCandidate": true }),
        reply_tx: tx_wl_list,
    });
    assert!(!rx_wl_list.recv().unwrap().ok);

    let (tx_wl_search, rx_wl_search) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "session_search", "query": "auth", "worldlineCandidate": true }),
        reply_tx: tx_wl_search,
    });
    assert!(!rx_wl_search.recv().unwrap().ok);

    // Non-worldline session_list_live returns enriched metadata with secrets redacted.
    let (tx_live, rx_live) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({ "type": "session_list_live", "projectKey": proj_key }),
        reply_tx: tx_live,
    });
    let live_resp = rx_live.recv().unwrap();
    assert!(live_resp.ok);
    let sessions = live_resp.data.unwrap()["sessions"]
        .as_array()
        .unwrap()
        .clone();
    let row = sessions
        .iter()
        .find(|s| s["terminalId"] == t_worker)
        .unwrap();
    assert_eq!(row["status"], "blocked");
    assert_eq!(row["waitingOnTasks"], json!(["T2"]));
    assert_eq!(row["reviewTasks"], json!(["T1 R2"]));
    let sub_ids = row["activeSubagentIds"].as_array().unwrap();
    assert_eq!(sub_ids.len(), 1);
    assert!(!sub_ids[0].as_str().unwrap().contains(secret_val));
    assert!(!row["blockedReason"].as_str().unwrap().contains(secret_val));
    assert!(!row["ownerTaskText"].as_str().unwrap().contains(secret_val));

    // Exited tab drops ghost activeSubagentIds and ignores stale Done task blocked_reason.
    let done_row = sessions
        .iter()
        .find(|s| s["terminalId"] == t_done_owner)
        .unwrap();
    assert_eq!(done_row["status"], "exited");
    assert_eq!(done_row["activeSubagentIds"], json!([]));
    assert!(done_row["blockedReason"].is_null());

    // Seed a session file containing the secret and verify session_search redacts it.
    let sessions_root = crate::commands::resolve_sessions_root_for_project(&data_dir, &proj_key);
    let sess_cur = sessions_root.join("sess-secret").join("current");
    fs::create_dir_all(&sess_cur).unwrap();
    fs::write(
        sess_cur.join("session.jsonl"),
        format!(
            "{{\"type\":\"message\",\"storageSeq\":1,\"message\":{{\"role\":\"user\",\"content\":\"token is {secret_val} needle-match\"}}}}\n"
        ),
    )
    .unwrap();
    let (tx_search, rx_search) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_search",
            "projectKey": proj_key,
            "query": "needle-match",
        }),
        reply_tx: tx_search,
    });
    let search_resp = rx_search.recv().unwrap();
    assert!(search_resp.ok);
    let rendered = search_resp.data.unwrap().to_string();
    assert!(rendered.contains("needle-match"));
    assert!(
        !rendered.contains(secret_val),
        "session_search leaked SecretVault value: {rendered}"
    );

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
        usage: None,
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
        usage: None,
    };
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        parent_tid.clone(),
        res2,
        Instant::now(),
    ));

    state.poll_pending_async_subagent_wakeups();
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());

    // Case 3: Parent is busy (past old 2s grace) -> never steal result.json while active;
    // keep queued while result.json exists, drop immediately once fan-in consumes it,
    // and deliver only when parent becomes idle with result.json still present.
    let res3 = SubagentResultFile {
        version: SUBAGENT_RESULT_VERSION,
        run_id: "bg-3".into(),
        outcome: SubagentOutcome::Settled,
        result: "Finished while parent busy.".into(),
        error: None,
        flags: Vec::new(),
        touched: Vec::new(),
        settled_at: 300,
        usage: None,
    };
    write_subagent_result_file(&events_dir, &parent_tid, &res3).unwrap();
    let res3_path = events_dir.join(subagent_result_file_name(&parent_tid, "bg-3").unwrap());
    let old_queued_at = Instant::now() - std::time::Duration::from_secs(30);
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: parent_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("run-parent".into()),
        },
    });
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        parent_tid.clone(),
        res3.clone(),
        old_queued_at,
    ));

    state.poll_pending_async_subagent_wakeups();
    assert!(
        res3_path.exists(),
        "busy parent must retain ownership of result.json"
    );
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());
    assert_eq!(state.plan_board_ui.pending_async_subagent_wakeups.len(), 1);

    // Parent goes idle while result.json is still present -> wakeup delivers now.
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: parent_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    state.poll_pending_async_subagent_wakeups();
    let msgs3 = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(msgs3.len(), 1);
    assert_eq!(msgs3[0].from_session_id.as_deref(), Some("bg-3"));
    assert!(!res3_path.exists());

    // Parent is busy and synchronous fan-in already removed result.json -> drop queued wakeup.
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: parent_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("run-parent-2".into()),
        },
    });
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        parent_tid.clone(),
        res3,
        old_queued_at,
    ));
    state.poll_pending_async_subagent_wakeups();
    assert!(
        state
            .plan_board_ui
            .pending_async_subagent_wakeups
            .is_empty()
    );
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn multi_waiter_notify_on_done_delivers_to_parent_and_peer() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("multi-waiter-data");
    let proj_dir = temp_dir("multi-waiter-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let child_tid = state.terminals.seed_demo_tab("agent", b"child\r\n");
    let peer_tid = state.terminals.seed_demo_tab("agent", b"peer\r\n");

    let child_session_file = data_dir.join("multi-child-bundle/current/session.jsonl");
    fs::create_dir_all(child_session_file.parent().unwrap()).unwrap();
    fs::write(
        &child_session_file,
        "{\"type\":\"message\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Shared child finished.\"}]}}\n",
    )
    .unwrap();

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        t.project_key = proj_key.clone();
        t.title = "Parent A".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent-a".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
        t.project_key = proj_key.clone();
        t.title = "Child B".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child-b".into()),
            session_file: Some(child_session_file),
        };
        t.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-parent-a".into()),
            notify_on_settle: true,
        });
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == peer_tid) {
        t.project_key = proj_key;
        t.title = "Peer C".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-peer-c".into()),
            session_file: None,
        };
    }

    // Peer C sends session_send to Child B with notifyOnDone: true.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_send",
            "sourceTerminalId": peer_tid,
            "sourceSessionId": "sess-peer-c",
            "targetTerminalId": child_tid,
            "message": "Ping me when done",
            "notifyOnDone": true
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "expected ok, got: {:?}", resp.error);
    assert_eq!(
        resp.data.as_ref().and_then(|d| d["notifyOnDone"].as_bool()),
        Some(true)
    );

    // Primary handoff_parent A must NOT be overwritten; Peer C lives in settle_waiters.
    {
        let child = state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == child_tid)
            .unwrap();
        assert_eq!(
            child
                .handoff_parent
                .as_ref()
                .map(|p| p.terminal_id.as_str()),
            Some(parent_tid.as_str())
        );
        assert_eq!(child.settle_waiters.len(), 1);
        assert_eq!(child.settle_waiters[0].terminal_id, peer_tid);
    }

    // Child B consumes Peer C's message before settling -> BOTH Parent A and Peer C receive HandoffCompleted.
    let child_msgs = drain_session_inbox(&events_dir, &child_tid, "test-b");
    assert_eq!(child_msgs.len(), 1);
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: child_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });

    let parent_msgs = drain_session_inbox(&events_dir, &parent_tid, "test-a");
    assert_eq!(parent_msgs.len(), 1);
    assert_eq!(parent_msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(parent_msgs[0].remaining_siblings, Some(0));
    assert_eq!(parent_msgs[0].body, "Shared child finished.");

    let peer_msgs = drain_session_inbox(&events_dir, &peer_tid, "test-c");
    assert_eq!(peer_msgs.len(), 1);
    assert_eq!(peer_msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(peer_msgs[0].remaining_siblings, None);
    assert_eq!(peer_msgs[0].body, "Shared child finished.");

    // Second settle delivers nothing.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: child_tid,
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test-a").is_empty());
    assert!(drain_session_inbox(&events_dir, &peer_tid, "test-c").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_post_and_read_upsert_isolate_broadcast_and_render() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("board-ipc-data");
    let proj_dir = temp_dir("board-ipc-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let author_tid = state.terminals.seed_demo_tab("agent", b"author\r\n");
    let peer_tid = state.terminals.seed_demo_tab("agent", b"peer\r\n");
    let other_proj_tid = state.terminals.seed_demo_tab("agent", b"other\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == author_tid) {
        t.project_key = proj_key.clone();
        t.title = "Backend".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-author".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == peer_tid) {
        t.project_key = proj_key.clone();
        t.title = "Frontend".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-peer".into()),
            session_file: None,
        };
    }
    if let Some(t) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == other_proj_tid)
    {
        t.project_key = "other-proj".into();
        t.title = "Other".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-other".into()),
            session_file: None,
        };
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: peer_tid.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-peer".into()),
        title: "Frontend".into(),
        parent_terminal_id: Some(author_tid.clone()),
        task_text: Some("Build signup form".into()),
        paths: vec!["src/signup.tsx".into()],
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: other_proj_tid.clone(),
        project_key: "other-proj".into(),
        session_id: Some("sess-other".into()),
        title: "Other".into(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // hop > 4 rejected.
    assert!(
        !send_cmd(
            &mut state,
            json!({
                "type": "plan_board_post",
                "terminalId": author_tid,
                "topic": "contract:POST /api/signup",
                "message": "bad hop",
                "hop": 5
            })
        )
        .ok
    );

    // Post initial contract -> broadcasts to peer only (excludes sender and other project).
    let post1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "sourceSessionId": "sess-author",
            "topic": "contract:POST /api/signup",
            "message": "Returns { userId: string }",
            "hop": 2
        }),
    );
    assert!(post1.ok, "post1 failed: {:?}", post1.error);
    let note_id_1 = post1.data.as_ref().unwrap()["noteId"]
        .as_str()
        .unwrap()
        .to_string();

    let peer_msgs = drain_session_inbox(&events_dir, &peer_tid, "test-peer");
    assert_eq!(peer_msgs.len(), 1);
    assert_eq!(peer_msgs[0].kind, SessionInboxKind::BoardNote);
    assert_eq!(
        peer_msgs[0].topic.as_deref(),
        Some("contract:POST /api/signup")
    );
    assert_eq!(peer_msgs[0].hop, 2);
    assert!(drain_session_inbox(&events_dir, &author_tid, "test-author").is_empty());
    assert!(drain_session_inbox(&events_dir, &other_proj_tid, "test-other").is_empty());

    // Posting same named topic upserts in place.
    let post2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:POST /api/signup",
            "message": "Returns { userId: string, token: string }",
            "broadcast": false
        }),
    );
    assert!(post2.ok);
    assert_eq!(
        post2.data.as_ref().unwrap()["noteId"].as_str(),
        Some(note_id_1.as_str())
    );

    // plan_board_read isolates by project.
    let read_main = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_read",
            "terminalId": peer_tid
        }),
    );
    assert!(read_main.ok);
    let main_data = read_main.data.unwrap();
    assert_eq!(main_data["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(main_data["notes"].as_array().unwrap().len(), 1);
    assert_eq!(
        main_data["notes"][0]["body"].as_str(),
        Some("Returns { userId: string, token: string }")
    );

    let read_other = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_read",
            "terminalId": other_proj_tid
        }),
    );
    assert!(read_other.ok);
    let other_data = read_other.data.unwrap();
    assert_eq!(other_data["sessions"].as_array().unwrap().len(), 1);
    assert!(other_data["notes"].as_array().unwrap().is_empty());

    // Render Plan Board pane with active sessions and shared notes.
    // Auto-select lands on Notes when there are notes and no tasks.
    let mut rt = test_runtime_with(state);
    rt.state.open_plan_board_panel();
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("plan-notes-header").is_some());
    assert!(rt.presented("plan-note-0").is_some());
    rt.click("plan-tab-sessions");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("plan-sessions-header").is_some());
    assert!(rt.presented("plan-session-0").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn submit_human_board_note_parses_topic_and_broadcasts_hop_zero() {
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::TerminalTabKind;

    let data_dir = temp_dir("human-note-data");
    let proj_dir = temp_dir("human-note-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let agent_tid = state.terminals.seed_demo_tab("agent", b"agent\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == agent_tid) {
        t.project_key = proj_key;
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-agent".into()),
            session_file: None,
        };
    }

    state.plan_board_ui.new_note_input.text = "auth: use RS256 tokens".into();
    state.submit_human_board_note();

    assert!(state.plan_board_ui.new_note_input.text.is_empty());
    assert_eq!(state.plan_board_ui.board_notes.len(), 1);
    assert_eq!(state.plan_board_ui.board_notes[0].topic, "auth");
    assert_eq!(state.plan_board_ui.board_notes[0].body, "use RS256 tokens");
    assert_eq!(
        state.plan_board_ui.board_notes[0].author_title.as_deref(),
        Some("You")
    );

    let msgs = drain_session_inbox(&events_dir, &agent_tid, "test-agent");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].kind, SessionInboxKind::BoardNote);
    assert_eq!(msgs[0].topic.as_deref(), Some("auth"));
    assert_eq!(msgs[0].hop, 0);
    assert_eq!(msgs[0].body, "use RS256 tokens");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_shared_note_wraps_inside_card_without_horizontal_overflow() {
    let data_dir = temp_dir("note-wrap-data");
    let proj_dir = temp_dir("note-wrap-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();

    state.plan_board_ui.new_note_input.text =
        "ordenes: Para quienes siguen revisando, prioricen escribir informes por secciones y usen su copia exclusiva .rwy-orders.NbZI40/N/docs/audit/technical-foundations-overflow-check.md antes del cierre final."
            .into();
    state.submit_human_board_note();

    let mut rt = test_runtime_with(state);
    rt.state.open_plan_board_panel();
    rt.frame(1.0 / 60.0);

    let (card_rect, _) = rt.presented("plan-note-0").expect("note card presented");
    let (body_rect, _) = rt
        .presented("plan-note-body-0")
        .expect("note body presented");
    let (text_rect, _) = rt
        .presented("plan-note-body-text-0")
        .expect("note body text presented");

    assert!(
        text_rect[0] >= card_rect[0],
        "note text x {} should be inside card x {}",
        text_rect[0],
        card_rect[0]
    );
    assert!(
        text_rect[0] + text_rect[2] <= card_rect[0] + card_rect[2] + 0.5,
        "note text right {} exceeds card right {}",
        text_rect[0] + text_rect[2],
        card_rect[0] + card_rect[2]
    );
    assert!(
        body_rect[0] + body_rect[2] <= card_rect[0] + card_rect[2] + 0.5,
        "note body right {} exceeds card right {}",
        body_rect[0] + body_rect[2],
        card_rect[0] + card_rect[2]
    );
    assert!(
        text_rect[3] > 24.0,
        "expected wrapped multi-line note height > 24.0, got {}",
        text_rect[3]
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn board_sessions_track_tool_end_paths_and_agent_settled_status() {
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_terminal::state::TerminalTabKind;

    let data_dir = temp_dir("board-session-track-data");
    let proj_dir = temp_dir("board-session-track-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let t_root = state.terminals.seed_demo_tab("root", b"root\r\n");
    let tid = state.terminals.seed_demo_tab("agent", b"worker\r\n");
    let tid2 = state.terminals.seed_demo_tab("agent2", b"sibling\r\n");
    for t in &mut state.terminals.tabs {
        if t.id == t_root || t.id == tid || t.id == tid2 {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(format!("sess-{}", t.id)),
                session_file: None,
            };
        }
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: tid.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-w".into()),
        title: "Worker".into(),
        parent_terminal_id: Some(t_root.clone()),
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: tid2.clone(),
        project_key: proj_key,
        session_id: Some("sess-s".into()),
        title: "Sibling".into(),
        parent_terminal_id: Some(t_root.clone()),
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some("src/api.rs".into()),
        },
    });
    // Duplicate path should not be recorded twice.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "write_file".into(),
            ok: true,
            path: Some("src/api.rs".into()),
        },
    });
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });

    // Sibling is still working, so worker stays visible as Done until Clear done.
    let entry = state
        .plan_board_ui
        .board_sessions
        .iter()
        .find(|s| s.terminal_id == tid)
        .unwrap();
    assert_eq!(entry.paths, vec!["src/api.rs".to_string()]);
    assert_eq!(entry.status, BoardSessionStatus::Done);

    // Clear done closes the finished worker tab while keeping the still-working sibling and primary root open.
    state.clear_finished_board_sessions();
    assert!(!state.terminals.tabs.iter().any(|t| t.id == tid));
    assert!(state.terminals.tabs.iter().any(|t| t.id == tid2));
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_root));
    assert!(
        !state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == tid)
    );
    assert!(
        !state
            .effective_board_sessions_for_project(&state.active_project_key())
            .iter()
            .any(|s| s.terminal_id == tid)
    );

    // Settling the last sibling leaves it visible as Done until Clear done is clicked.
    let active_proj = state.active_project_key();
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid2.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == tid2 && s.status == BoardSessionStatus::Done)
    );
    assert!(
        state
            .effective_board_sessions_for_project(&active_proj)
            .iter()
            .any(|s| s.terminal_id == tid2 && s.status == BoardSessionStatus::Done)
    );

    // Clear done closes tid2 while preserving the primary root session.
    state.clear_finished_board_sessions();
    assert!(state.plan_board_ui.board_sessions.is_empty());
    let remaining = state.effective_board_sessions_for_project(&active_proj);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].terminal_id, t_root);
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_root));
    assert!(!state.terminals.tabs.iter().any(|t| t.id == tid));
    assert!(!state.terminals.tabs.iter().any(|t| t.id == tid2));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_send_suppresses_duplicates_and_resets_after_file_edit() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-dedupe-data");
    let proj_dir = temp_dir("session-dedupe-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let sender_tid = state.terminals.seed_demo_tab("agent", b"sender\r\n");
    let target_tid = state.terminals.seed_demo_tab("agent", b"target\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == sender_tid) {
        t.project_key = proj_key.clone();
        t.title = "Sender".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-sender".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == target_tid) {
        t.project_key = proj_key;
        t.title = "Target".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-target".into()),
            session_file: None,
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

    // First send delivers.
    let first = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": sender_tid,
            "targetTerminalId": target_tid,
            "message": "Check   the API\nschema"
        }),
    );
    assert!(first.ok);
    assert_eq!(
        drain_session_inbox(&events_dir, &target_tid, "test").len(),
        1
    );

    // Same normalized text (case + whitespace) is suppressed.
    let dup = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": sender_tid,
            "targetTerminalId": target_tid,
            "message": "check the api schema"
        }),
    );
    assert!(dup.ok);
    assert_eq!(
        dup.data.as_ref().and_then(|d| d["deduplicated"].as_bool()),
        Some(true)
    );
    assert!(drain_session_inbox(&events_dir, &target_tid, "test").is_empty());

    // A successful file-edit ToolEnd clears duplicate tracking for sender.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: sender_tid.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some("src/schema.rs".into()),
        },
    });
    let after_edit = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": sender_tid,
            "targetTerminalId": target_tid,
            "message": "check the api schema"
        }),
    );
    assert!(after_edit.ok);
    assert_eq!(
        after_edit
            .data
            .as_ref()
            .and_then(|d| d["deduplicated"].as_bool()),
        None
    );
    assert_eq!(
        drain_session_inbox(&events_dir, &target_tid, "test").len(),
        1
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_post_skips_unchanged_broadcast_and_targets_working_peers() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("board-smart-bcast-data");
    let proj_dir = temp_dir("board-smart-bcast-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let author_tid = state.terminals.seed_demo_tab("agent", b"author\r\n");
    let working_tid = state.terminals.seed_demo_tab("agent", b"working\r\n");
    let done_tid = state.terminals.seed_demo_tab("agent", b"done\r\n");
    let idle_tid = state.terminals.seed_demo_tab("agent", b"idle\r\n");

    for (tid, sid, title) in [
        (&author_tid, "sess-author", "Author"),
        (&working_tid, "sess-working", "Working"),
        (&done_tid, "sess-done", "Done"),
        (&idle_tid, "sess-idle", "Idle"),
    ] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.title = title.into();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: working_tid.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-working".into()),
        title: "Working".into(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: done_tid.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-done".into()),
        title: "Done".into(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Done,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // Agent post reaches only working peers (skips author, done, and idle).
    let post1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:auth",
            "message": "Use bearer tokens"
        }),
    );
    assert!(post1.ok);
    assert_eq!(
        drain_session_inbox(&events_dir, &working_tid, "test").len(),
        1
    );
    assert!(drain_session_inbox(&events_dir, &done_tid, "test").is_empty());
    assert!(drain_session_inbox(&events_dir, &idle_tid, "test").is_empty());
    assert!(drain_session_inbox(&events_dir, &author_tid, "test").is_empty());

    // Reposting identical body skips broadcast completely.
    let post_same = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:auth",
            "message": "Use bearer tokens"
        }),
    );
    assert!(post_same.ok);
    assert!(
        post_same.data.as_ref().unwrap()["notifiedTerminals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(drain_session_inbox(&events_dir, &working_tid, "test").is_empty());

    // Human UI post (author_terminal_id: None) broadcasts to all live project Agent tabs.
    state.plan_board_ui.new_note_input.text = "guidance: freeze API".into();
    state.submit_human_board_note();
    for tid in [&author_tid, &working_tid, &done_tid, &idle_tid] {
        assert_eq!(
            drain_session_inbox(&events_dir, tid, "test").len(),
            1,
            "expected human note broadcast to reach {tid}"
        );
    }

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn board_post_status_defaults_to_no_broadcast_and_skips_unrelated_handoff_family() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{
        BoardSessionEntry, BoardSessionStatus, MAX_BOARD_NOTE_BODY_CHARS,
    };
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("board-status-family-data");
    let proj_dir = temp_dir("board-status-family-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let other_parent_tid = state.terminals.seed_demo_tab("agent", b"other-parent\r\n");
    let author_tid = state.terminals.seed_demo_tab("agent", b"author\r\n");
    let sibling_tid = state.terminals.seed_demo_tab("agent", b"sibling\r\n");
    let cousin_tid = state.terminals.seed_demo_tab("agent", b"cousin\r\n");
    let top_tid = state.terminals.seed_demo_tab("agent", b"top\r\n");

    for (tid, sid, title) in [
        (&parent_tid, "sess-parent", "Parent"),
        (&other_parent_tid, "sess-other-parent", "OtherParent"),
        (&author_tid, "sess-author", "Author"),
        (&sibling_tid, "sess-sibling", "Sibling"),
        (&cousin_tid, "sess-cousin", "Cousin"),
        (&top_tid, "sess-top", "Top"),
    ] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.title = title.into();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    let set_parent = |state: &mut AppState, tid: &str, parent: &str| {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            t.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: parent.to_string(),
                session_id: None,
                notify_on_settle: false,
            });
        }
    };
    set_parent(&mut state, &author_tid, &parent_tid);
    set_parent(&mut state, &sibling_tid, &parent_tid);
    set_parent(&mut state, &cousin_tid, &other_parent_tid);

    for (tid, sid, title) in [
        (&sibling_tid, "sess-sibling", "Sibling"),
        (&cousin_tid, "sess-cousin", "Cousin"),
        (&top_tid, "sess-top", "Top"),
    ] {
        state.plan_board_ui.board_sessions.push(BoardSessionEntry {
            terminal_id: tid.clone(),
            project_key: proj_key.clone(),
            session_id: Some(sid.into()),
            title: title.into(),
            parent_terminal_id: None,
            task_text: None,
            paths: Vec::new(),
            status: BoardSessionStatus::Working,
            waiting_on_tasks: Vec::new(),
            messageable: true,
        });
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // status + omitted broadcast defaults to no broadcast.
    let status_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "status:family",
            "kind": "status",
            "message": "author is working"
        }),
    );
    assert!(status_post.ok, "{:?}", status_post.error);
    assert!(
        status_post.data.as_ref().unwrap()["notifiedTerminals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(drain_session_inbox(&events_dir, &sibling_tid, "test").is_empty());

    // status + explicit broadcast:true still notifies the working sibling.
    let loud_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "status:loud",
            "kind": "status",
            "broadcast": true,
            "message": "author is blocked-ish"
        }),
    );
    assert!(loud_post.ok, "{:?}", loud_post.error);
    assert_eq!(
        drain_session_inbox(&events_dir, &sibling_tid, "test").len(),
        1
    );

    // contract + omitted broadcast defaults to broadcast, but the unrelated
    // cousin handoff family is excluded while sibling/top-level peers receive it.
    let contract_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:family",
            "kind": "contract",
            "message": "schema v3"
        }),
    );
    assert!(contract_post.ok, "{:?}", contract_post.error);
    let notified = contract_post.data.as_ref().unwrap()["notifiedTerminals"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        notified
            .iter()
            .any(|t| t.as_str() == Some(sibling_tid.as_str())),
        "sibling should be notified: {notified:?}"
    );
    assert!(
        notified
            .iter()
            .any(|t| t.as_str() == Some(top_tid.as_str())),
        "top-level peer should be notified: {notified:?}"
    );
    assert!(
        !notified
            .iter()
            .any(|t| t.as_str() == Some(cousin_tid.as_str())),
        "unrelated handoff family should be excluded: {notified:?}"
    );
    assert!(drain_session_inbox(&events_dir, &cousin_tid, "test").is_empty());

    // 6,000-char contract note fits the raised 8,000 limit; +1 over rejects.
    let big_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:big",
            "kind": "contract",
            "message": "x".repeat(6_000)
        }),
    );
    assert!(big_post.ok, "{:?}", big_post.error);
    let over_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:over",
            "kind": "contract",
            "message": "x".repeat(MAX_BOARD_NOTE_BODY_CHARS + 1)
        }),
    );
    assert!(!over_post.ok);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn external_coordinator_hops_are_per_target_and_reset_on_plan_progress() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("ext-per-target-data");
    let proj_dir = temp_dir("ext-per-target-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();

    let ext_tid = state.terminals.seed_demo_tab("Claude", b"");
    let mut targets = Vec::new();
    for _ in 0..5 {
        targets.push(state.terminals.seed_demo_tab("agent", b"worker\r\n"));
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_tid) {
        tab.project_key = proj_key.clone();
        tab.hooks_installed = true;
        tab.kind = TerminalTabKind::ExternalCli {
            id: "claude".into(),
            label: "Claude".into(),
            program: "claude".into(),
            session_id: Some("ext-sess".into()),
        };
    }
    for (i, tid) in targets.iter().enumerate() {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.project_key = proj_key.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(format!("worker-sess-{i}")),
                session_file: None,
            };
        }
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };
    let send_to = |state: &mut AppState, target: &str, message: &str| {
        send_cmd(
            state,
            json!({
                "type": "session_send",
                "sourceTerminalId": ext_tid,
                "targetTerminalId": target,
                "message": message
            }),
        )
    };

    // One message to each of five distinct workers succeeds at hop 1.
    for (i, target) in targets.iter().enumerate() {
        let resp = send_to(&mut state, target, &format!("assignments {i}"));
        assert!(resp.ok, "send to {target} failed: {:?}", resp.error);
        assert_eq!(resp.data.unwrap()["hop"].as_u64(), Some(1));
    }
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .unattributed_hop_for(&ext_tid),
        0,
        "per-pair sends must not overwrite the global unattributed floor"
    );

    // Repeated sends to the same worker still trip the guard on the 5th.
    for i in 2..=4u64 {
        let resp = send_to(&mut state, &targets[0], &format!("follow-up {i}"));
        assert!(resp.ok, "follow-up {i} failed: {:?}", resp.error);
        assert_eq!(resp.data.unwrap()["hop"].as_u64(), Some(i));
    }
    let overflow = send_to(&mut state, &targets[0], "follow-up overflow");
    assert!(!overflow.ok);

    // plan_task_add is orchestration progress and resets external hops.
    let add_resp = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": ext_tid,
            "tasks": [{ "text": "Resettable task" }]
        }),
    );
    assert!(add_resp.ok, "{:?}", add_resp.error);
    assert!(
        !state
            .plan_board_ui
            .peer_hop_tracker
            .has_any_entry_for_terminal(&ext_tid)
    );
    let after_add = send_to(&mut state, &targets[0], "after add");
    assert!(after_add.ok, "{:?}", after_add.error);
    assert_eq!(after_add.data.unwrap()["hop"].as_u64(), Some(1));

    // Fill back up, then plan_task_complete(done) also resets.
    for i in 2..=4u64 {
        let resp = send_to(&mut state, &targets[0], &format!("refill {i}"));
        assert!(resp.ok, "refill {i} failed: {:?}", resp.error);
    }
    let complete_resp = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": ext_tid,
            "taskIndex": 0
        }),
    );
    assert!(complete_resp.ok, "{:?}", complete_resp.error);
    assert!(
        !state
            .plan_board_ui
            .peer_hop_tracker
            .has_any_entry_for_terminal(&ext_tid)
    );
    let after_complete = send_to(&mut state, &targets[0], "after complete");
    assert!(after_complete.ok, "{:?}", after_complete.error);
    assert_eq!(after_complete.data.unwrap()["hop"].as_u64(), Some(1));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn dispatch_roster_note_is_delivered_with_selt_from_title() {
    use selt_shared::session_inbox::{append_session_inbox_message, drain_session_inbox};

    let events_dir = temp_dir("dispatch-roster-events");
    let msg = crate::plan_board_workers::dispatch_roster_inbox_message(
        "Dispatched sibling workers in this batch:\n- **Worker B** (terminal=`term-2`)".to_string(),
    );
    assert_eq!(msg.from_title.as_deref(), Some("Selt"));
    assert_eq!(msg.topic.as_deref(), Some("dispatch-roster"));
    assert!(msg.from_terminal_id.is_none());
    assert_eq!(msg.hop, 0);

    // The delivered note (inbox round-trip) keeps the Selt sender title.
    append_session_inbox_message(&events_dir, "term-1", &msg).unwrap();
    let delivered = drain_session_inbox(&events_dir, "term-1", "test");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].from_title.as_deref(), Some("Selt"));
    assert_eq!(delivered[0].topic.as_deref(), Some("dispatch-roster"));
    assert!(delivered[0].from_terminal_id.is_none());
    assert_eq!(delivered[0].hop, 0);
    assert!(delivered[0].body.contains("term-2"));

    let _ = fs::remove_dir_all(&events_dir);
}

#[test]
fn external_inbox_hop_reset_only_clears_per_target_on_reset_messages() {
    use selt_shared::session_inbox::{SessionInboxKind, SessionInboxMessage};

    let data_dir = temp_dir("external-inbox-hop-reset-data");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let tid = "term-1";

    // False-reset edge: global hops are 0 and a non-resetting TaskUnblocked is
    // delivered; per-pair hops must survive even though max hop stays unchanged.
    state
        .plan_board_ui
        .peer_hop_tracker
        .record_peer_hop(tid, "term-2", 4);
    let unblocked = SessionInboxMessage::new(SessionInboxKind::TaskUnblocked, "task unblocked");
    state.apply_external_inbox_hops(tid, std::slice::from_ref(&unblocked), false);
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(tid, "term-2"),
        4,
        "non-resetting TaskUnblocked must preserve per-pair hops"
    );
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .unattributed_hop_for(tid),
        0,
        "unattributed hops stay 0"
    );

    // Missed-reset edge: [HumanBoardNote, AgentBoardNote] ends at hops == 1,
    // but the human note resets, so per-pair hops must clear.
    let human = SessionInboxMessage::new(SessionInboxKind::BoardNote, "human note");
    let mut agent = SessionInboxMessage::new(SessionInboxKind::BoardNote, "agent note");
    agent.from_terminal_id = Some("term-9".to_string());
    state.apply_external_inbox_hops(tid, &[human, agent], false);
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .max_hop_for_terminal(tid),
        1,
        "reset followed by one agent board note lands at hops == 1"
    );
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(tid, "term-2"),
        0,
        "hop-resetting batch must clear per-pair hops for {tid}"
    );

    let _ = fs::remove_dir_all(&data_dir);
}

#[test]
fn new_note_input_focus_edit_command_and_blur_on_pane_switch() {
    use crate::app::RightPane;

    let data_dir = temp_dir("note-focus-data");
    let proj_dir = temp_dir("note-focus-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    state.open_plan_board_panel();
    state.plan_board_ui.new_note_input.text = "contract: v2".into();
    state.plan_board_ui.new_note_input.focused = true;

    assert!(state.has_focused_text_input());

    let mut rt = test_runtime_with(state);
    rt.update(|s, tx| {
        s.dispatch_edit_command("select-all", tx);
    });
    assert_eq!(
        rt.state.plan_board_ui.new_note_input.selected(),
        "contract: v2"
    );

    rt.state.set_right_pane(RightPane::Editor);
    assert!(!rt.state.plan_board_ui.new_note_input.focused);
    assert!(!rt.state.has_focused_text_input());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn close_terminal_tab_cleans_board_state_and_resets_active_tasks() {
    use std::time::Instant;

    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};

    let data_dir = temp_dir("close-tab-clean-data");
    let proj_dir = temp_dir("close-tab-clean-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let tid = state.terminals.seed_demo_tab("agent", b"worker\r\n");
    let other_tid = state.terminals.seed_demo_tab("agent", b"other\r\n");

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: tid.clone(),
        project_key: proj_key,
        session_id: Some("sess-w".into()),
        title: "Worker".into(),
        parent_terminal_id: None,
        task_text: Some("Build feature".into()),
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });
    state.plan_board_ui.tasks.push(PlanTask {
        id: None,
        text: "Build feature".into(),
        paths: vec!["src/lib.rs".into()],
        depends_on: Vec::new(),
        invariants: Vec::new(),
        state: PlanTaskState::Active,
        model: None,
        worker_id: Some(format!("{tid}:w1")),
        claimed: Some(vec!["src/lib.rs".into()]),
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: None,
        owner_session_id: None,
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: None,
        review_round: 0,
    });
    state.plan_board_ui.workers.insert(
        format!("{tid}:w1"),
        crate::plan_board_workers::DispatchedWorker {
            project_key: state.active_project_key(),
            owner_terminal_id: None,
            paths: vec!["src/lib.rs".into()],
            tool_outcomes: std::collections::BTreeMap::new(),
        },
    );
    state.plan_board_ui.recent_session_sends.push_back((
        tid.clone(),
        other_tid.clone(),
        42,
        Instant::now(),
    ));
    state.plan_board_ui.recent_session_sends.push_back((
        other_tid.clone(),
        tid.clone(),
        43,
        Instant::now(),
    ));

    let idx = state
        .terminals
        .tabs
        .iter()
        .position(|t| t.id == tid)
        .unwrap();
    state.close_terminal_tab_by_index(idx);

    assert!(
        !state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == tid)
    );
    assert!(
        !state
            .plan_board_ui
            .workers
            .keys()
            .any(|wid| wid.starts_with(&format!("{tid}:")))
    );
    assert!(state.plan_board_ui.recent_session_sends.is_empty());
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Pending);
    assert!(state.plan_board_ui.tasks[0].worker_id.is_none());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn agent_start_transitions_done_board_session_back_to_working() {
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};

    let data_dir = temp_dir("agent-start-reopen-data");
    let proj_dir = temp_dir("agent-start-reopen-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let tid = state.terminals.seed_demo_tab("agent", b"worker\r\n");

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: tid.clone(),
        project_key: proj_key,
        session_id: Some("sess-w".into()),
        title: "Worker".into(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Done,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: tid.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("run-2".into()),
        },
    });

    let entry = state
        .plan_board_ui
        .board_sessions
        .iter()
        .find(|s| s.terminal_id == tid)
        .unwrap();
    assert_eq!(entry.status, BoardSessionStatus::Working);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn notify_on_done_waiter_defers_while_target_inbox_has_pending_message() {
    use selt_shared::session_inbox::{
        SessionInboxKind, SessionInboxMessage, append_session_inbox_message, drain_session_inbox,
    };
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    let data_dir = temp_dir("waiter-defer-data");
    let proj_dir = temp_dir("waiter-defer-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let child_tid = state.terminals.seed_demo_tab("agent", b"child\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child".into()),
            session_file: None,
        };
        t.settle_waiters.push(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
    }

    // Pending unread inbox message in child means the old turn settling must defer waiter drain.
    let pending = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "follow up");
    append_session_inbox_message(&events_dir, &child_tid, &pending).unwrap();

    state.notify_handoff_parent_if_armed(&child_tid, "success");
    assert!(drain_session_inbox(&events_dir, &parent_tid, "test").is_empty());
    assert_eq!(
        state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == child_tid)
            .unwrap()
            .settle_waiters
            .len(),
        1
    );

    // Once child drains its inbox, the next settle delivers to the waiter.
    let _ = drain_session_inbox(&events_dir, &child_tid, "child");
    state.notify_handoff_parent_if_armed(&child_tid, "success");
    let delivered = drain_session_inbox(&events_dir, &parent_tid, "test");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].kind, SessionInboxKind::HandoffCompleted);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn peer_notify_on_done_does_not_hijack_handoff_parent_when_none() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("no-hijack-data");
    let proj_dir = temp_dir("no-hijack-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let peer_tid = state.terminals.seed_demo_tab("agent", b"peer\r\n");
    let target_tid = state.terminals.seed_demo_tab("agent", b"target\r\n");
    for (tid, sid) in [(&peer_tid, "sess-peer"), (&target_tid, "sess-target")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_send",
            "sourceTerminalId": peer_tid,
            "sourceSessionId": "sess-peer",
            "targetTerminalId": target_tid,
            "message": "ping me when finished",
            "notifyOnDone": true
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);

    let target = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == target_tid)
        .unwrap();
    assert!(target.handoff_parent.is_none());
    assert_eq!(target.settle_waiters.len(), 1);
    assert_eq!(target.settle_waiters[0].terminal_id, peer_tid);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn smart_broadcast_reaches_waiting_sibling_and_idle_parent_skips_unrelated_idle() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("smart-bcast-rel-data");
    let proj_dir = temp_dir("smart-bcast-rel-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let parent_tid = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let author_tid = state.terminals.seed_demo_tab("agent", b"author\r\n");
    let sibling_tid = state.terminals.seed_demo_tab("agent", b"sibling\r\n");
    let unrelated_tid = state.terminals.seed_demo_tab("agent", b"unrelated\r\n");

    for (tid, sid) in [
        (&parent_tid, "sess-parent"),
        (&author_tid, "sess-author"),
        (&sibling_tid, "sess-sibling"),
        (&unrelated_tid, "sess-unrelated"),
    ] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    for tid in [&author_tid, &sibling_tid] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: parent_tid.clone(),
                session_id: Some("sess-parent".into()),
                notify_on_settle: true,
            });
        }
    }

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "terminalId": author_tid,
            "topic": "contract:sync",
            "message": "Ready for integration"
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);

    assert_eq!(
        drain_session_inbox(&events_dir, &parent_tid, "test").len(),
        1
    );
    assert_eq!(
        drain_session_inbox(&events_dir, &sibling_tid, "test").len(),
        1
    );
    assert!(drain_session_inbox(&events_dir, &unrelated_tid, "test").is_empty());
    assert!(drain_session_inbox(&events_dir, &author_tid, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn board_post_without_broadcast_succeeds_at_hop_zero_and_above_cap() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;

    let data_dir = temp_dir("board-hop-nobcast-data");
    let proj_dir = temp_dir("board-hop-nobcast-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("agent", b"a\r\n");

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    let hop0 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": tid,
            "topic": "notes:zero",
            "message": "Stored at hop 0",
            "hop": 0,
            "broadcast": false
        }),
    );
    assert!(hop0.ok, "expected hop 0 non-broadcast ok: {:?}", hop0.error);

    let hop9 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "terminalId": tid,
            "topic": "notes:high",
            "message": "Stored above cap",
            "hop": 9,
            "broadcast": false
        }),
    );
    assert!(hop9.ok, "expected hop 9 non-broadcast ok: {:?}", hop9.error);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn board_read_lazily_loads_plan_md_and_returns_manual_tabs() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("board-lazy-read-data");
    let proj_dir = temp_dir("board-lazy-read-proj");
    fs::write(proj_dir.join("PLAN.md"), "## Plan\n- Ship feature A\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let manual_tid = state.terminals.seed_demo_tab("agent", b"manual\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == manual_tid) {
        t.project_key = proj_key;
        t.title = "Manual Agent".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-manual".into()),
            session_file: None,
        };
    }

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_read",
            "terminalId": manual_tid
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    let data = resp.data.unwrap();
    let sessions = data["sessions"].as_array().unwrap();
    assert!(
        sessions.iter().any(|s| s["terminalId"] == manual_tid),
        "expected manual tab in sessions: {sessions:?}"
    );
    let tasks = data["tasks"].as_array().unwrap();
    assert!(
        tasks
            .iter()
            .any(|t| t["text"].as_str().unwrap_or("").contains("Ship feature A")),
        "expected lazy-loaded PLAN.md task in tasks: {tasks:?}"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn tool_end_cross_project_isolation_does_not_mark_active_project_task() {
    let data_dir = temp_dir("tool-end-iso-data");
    let proj_dir = temp_dir("tool-end-iso-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();

    let bg_tid = state.terminals.seed_demo_tab("agent", b"bg\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == bg_tid) {
        t.project_key = "other-project-key".into();
    }
    state.plan_board_ui.tasks.push(PlanTask {
        id: None,
        text: "Update `src/shared.rs`".into(),
        paths: vec!["src/shared.rs".into()],
        depends_on: Vec::new(),
        invariants: Vec::new(),
        state: PlanTaskState::Pending,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: None,
        owner_session_id: None,
        reviewer_terminal_id: None,
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: None,
        review_round: 0,
    });

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: bg_tid,
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some("src/shared.rs".into()),
        },
    });

    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Pending);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn board_notes_persistence_round_trips_across_app_state_instances() {
    let data_dir = temp_dir("board-notes-persist-data");
    let proj_dir = temp_dir("board-notes-persist-proj");

    let proj_key = {
        let mut state = AppState::with_data_dir(data_dir.clone());
        state.open_project_dir(&proj_dir).unwrap();
        let proj_key = state.active_project_key();
        let _ = state
            .post_plan_board_note_for_project(
                &proj_key,
                Some("schema"),
                "use uuid v4",
                None,
                None,
                None,
                None,
                Some("You"),
                0,
                false,
                true,
            )
            .unwrap();
        proj_key
    };

    let mut reloaded = AppState::with_data_dir(data_dir.clone());
    reloaded.ensure_board_notes_loaded_for_project(&proj_key);
    assert!(
        reloaded
            .plan_board_ui
            .board_notes
            .iter()
            .any(|n| n.project_key == proj_key && n.topic == "schema" && n.body == "use uuid v4"),
        "expected persisted note after reload"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_refuses_self_shell_and_cross_project() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-close-guards-data");
    let proj_dir = temp_dir("session-close-guards-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_agent = state.terminals.seed_demo_tab("agent", b"a\r\n");
    let t_shell = state.terminals.seed_demo_tab("shell", b"s\r\n");
    let t_other = state.terminals.seed_demo_tab("agent", b"o\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_agent) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-a".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_shell) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Shell {
            program: "/bin/sh".into(),
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_other) {
        t.project_key = "different-proj".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-other".into()),
            session_file: None,
        };
    }

    // Missing target identifiers.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_agent,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);

    // Unknown source terminal without explicit projectKey.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": "term-missing",
            "targetTerminalId": t_shell,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("Source terminal not found"));

    // Refuses closing self.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_agent,
            "targetTerminalId": t_agent,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_deref(),
        Some("Cannot close your own session tab")
    );

    // Refuses closing self when only sourceSessionId is supplied.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceSessionId": "sess-a",
            "targetTerminalId": t_agent,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_deref(),
        Some("Cannot close your own session tab")
    );

    // Refuses mismatched targetTerminalId + targetSessionId without closing either tab.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_agent,
            "targetTerminalId": t_agent,
            "targetSessionId": "sess-other",
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert_eq!(resp.error.as_deref(), Some("Target session is not open"));

    // Refuses closing plain Shell tab.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_agent,
            "targetTerminalId": t_shell,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert_eq!(
        resp.error.as_deref(),
        Some("Target terminal is a shell tab; only agent/CLI session tabs can be closed")
    );

    // Refuses closing cross-project tab.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_agent,
            "targetTerminalId": t_other,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_agent));
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_shell));
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_other));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_refuses_running_without_force_and_disarms_caller_notify_on_force() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("session-close-force-data");
    let proj_dir = temp_dir("session-close-force-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let t_parent = state.terminals.seed_demo_tab("agent", b"p\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"c\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_parent) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child) {
        t.project_key = proj_key.clone();
        t.title = "Worker B".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child".into()),
            session_file: None,
        };
        t.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
        t.settle_waiters.push(TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: true,
        });
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: t_child.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-child".into()),
        title: "Worker B".into(),
        parent_terminal_id: Some(t_parent.clone()),
        task_text: Some("Working".into()),
        paths: Vec::new(),
        status: BoardSessionStatus::Working,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    // Mark t_child busy via sidecar event too.
    state.terminals.activity.apply_sidecar_event(&SidecarEvent {
        terminal_id: t_child.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("run-1".into()),
        },
    });

    // Refused when force is omitted/false.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_child,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("still running") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Succeeds with force: true and does not emit a redundant self-inbox notification.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "terminalId": t_parent,
            "targetSessionId": "sess-child",
            "force": true,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    let data = resp.data.unwrap();
    assert_eq!(data["closedTerminalId"], t_child);
    assert_eq!(data["closedSessionId"], "sess-child");
    assert_eq!(data["title"], "Worker B");
    assert_eq!(data["forced"], true);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_child));
    assert!(
        !state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == t_child)
    );
    assert!(drain_session_inbox(&events_dir, &t_parent, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_succeeds_for_idle_session_and_cleans_board_sessions() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-close-idle-data");
    let proj_dir = temp_dir("session-close-idle-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_parent = state.terminals.seed_demo_tab("agent", b"p\r\n");
    let t_done = state.terminals.seed_demo_tab("agent", b"d\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_parent) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_done) {
        t.project_key = proj_key.clone();
        t.title = "Worker Done".into();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-done".into()),
            session_file: None,
        };
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: t_done.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-done".into()),
        title: "Worker Done".into(),
        parent_terminal_id: Some(t_parent.clone()),
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Done,
        waiting_on_tasks: Vec::new(),
        messageable: true,
    });

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_done,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    let data = resp.data.unwrap();
    assert_eq!(data["closedTerminalId"], t_done);
    assert_eq!(data["closedSessionId"], "sess-done");
    assert_eq!(data["title"], "Worker Done");
    assert_eq!(data["forced"], false);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_done));
    assert!(
        !state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == t_done)
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_refuses_idle_tab_with_pending_subagent_approval_or_wakeup_without_force() {
    use std::sync::mpsc;
    use std::time::Instant;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::subagent_approval::SubagentApprovalRequest;
    use selt_shared::subagent_wire::{
        SUBAGENT_RESULT_VERSION, SubagentOutcome, SubagentResultFile,
    };
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-close-subagents-data");
    let proj_dir = temp_dir("session-close-subagents-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_parent = state.terminals.seed_demo_tab("agent", b"p\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"c\r\n");

    for (tid, sid) in [(&t_parent, "sess-parent"), (&t_child, "sess-child")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
            if *tid == t_child {
                t.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
                    terminal_id: t_parent.clone(),
                    session_id: Some("sess-parent".into()),
                    notify_on_settle: false,
                });
            }
        }
    }

    // Pending subagent approval blocks close without force.
    state
        .plan_board_ui
        .pending_approvals
        .push(SubagentApprovalRequest {
            request_id: "req-close".into(),
            parent_terminal_id: t_child.clone(),
            run_id: "run-1".into(),
            command: "rm -rf /tmp/x".into(),
            reason: "test".into(),
            created_at: 1,
        });

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_child,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("background subagents") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Pending async subagent wakeup also blocks close without force.
    state.plan_board_ui.pending_approvals.clear();
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        t_child.clone(),
        SubagentResultFile {
            version: SUBAGENT_RESULT_VERSION,
            run_id: "bg-1".into(),
            outcome: SubagentOutcome::Settled,
            result: "done".into(),
            error: None,
            flags: Vec::new(),
            touched: Vec::new(),
            settled_at: 100,
            usage: None,
        },
        Instant::now(),
    ));

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_child,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("background subagents") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Allowed with force=true.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_child,
            "force": true,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_child));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_guards_live_external_cli_with_unknown_activity() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("session-close-ext-data");
    let proj_dir = temp_dir("session-close-ext-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_parent = state.terminals.seed_demo_tab("agent", b"p\r\n");
    let t_ext_unknown = state.terminals.seed_demo_tab("claude", b"c\r\n");
    let t_ext_done = state.terminals.seed_demo_tab("claude", b"d\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_parent) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-parent".into()),
            session_file: None,
        };
    }
    if let Some(t) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == t_ext_unknown)
    {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::ExternalCli {
            id: "claude".into(),
            label: "Claude".into(),
            program: "claude".into(),
            session_id: Some("ext-1".into()),
        };
        t.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: false,
        });
    }
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_ext_done) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::ExternalCli {
            id: "claude".into(),
            label: "Claude".into(),
            program: "claude".into(),
            session_id: Some("ext-2".into()),
        };
    }

    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: t_ext_done.clone(),
        project_key: proj_key.clone(),
        session_id: Some("ext-2".into()),
        title: "Claude Done".into(),
        parent_terminal_id: Some(t_parent.clone()),
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::Done,
        waiting_on_tasks: Vec::new(),
        messageable: false,
    });

    // Live ExternalCli with Unknown activity and no finished board entry is refused without force.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_ext_unknown,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("external CLI") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_ext_unknown));

    // Allowed with force=true.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_ext_unknown,
            "force": true,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_ext_unknown));

    // Live ExternalCli marked Done in board_sessions is allowed without force.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_ext_done,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_ext_done));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_refuses_unread_inbox_without_force_and_allows_with_force() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::{
        SessionInboxKind, SessionInboxMessage, append_session_inbox_message,
    };
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    use crate::plan_board_panel::BgSessionCloseCheck;

    let data_dir = temp_dir("session-close-inbox-data");
    let proj_dir = temp_dir("session-close-inbox-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let t_parent = state.terminals.seed_demo_tab("agent", b"p\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"c\r\n");

    for (tid, sid) in [(&t_parent, "sess-parent"), (&t_child, "sess-child")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
            if *tid == t_child {
                t.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
                    terminal_id: t_parent.clone(),
                    session_id: Some("sess-parent".into()),
                    notify_on_settle: false,
                });
            }
        }
    }

    let msg = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "follow up");
    append_session_inbox_message(&events_dir, &t_child, &msg).unwrap();

    // Synchronous path refuses unread inbox without force.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_child,
            "force": false,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("unread inbox") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Background completion helper refuses when has_pending_inbox == true.
    let (tx, rx) = mpsc::channel();
    state.complete_bg_session_close_check(BgSessionCloseCheck {
        target_tid: t_child.clone(),
        source_project: proj_key.clone(),
        source_tid: Some(t_parent.clone()),
        source_sid: Some("sess-parent".into()),
        has_pending_inbox: true,
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    assert!(
        resp.error
            .as_deref()
            .is_some_and(|e| e.contains("unread inbox") && e.contains("force=true"))
    );
    assert!(state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Background completion helper closes when has_pending_inbox == false.
    let (tx, rx) = mpsc::channel();
    state.complete_bg_session_close_check(BgSessionCloseCheck {
        target_tid: t_child.clone(),
        source_project: proj_key.clone(),
        source_tid: Some(t_parent.clone()),
        source_sid: Some("sess-parent".into()),
        has_pending_inbox: false,
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_child));

    // Force close bypasses unread inbox check as well.
    let t_forced = state.terminals.seed_demo_tab("agent", b"f\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_forced) {
        t.project_key = proj_key;
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-forced".into()),
            session_file: None,
        };
        t.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("sess-parent".into()),
            notify_on_settle: false,
        });
    }
    append_session_inbox_message(&events_dir, &t_forced, &msg).unwrap();

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "session_close",
            "sourceTerminalId": t_parent,
            "targetTerminalId": t_forced,
            "force": true,
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == t_forced));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_session_close_enforces_primary_protection_and_descendant_ownership() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("session-close-owner-data");
    let proj_dir = temp_dir("session-close-owner-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let p1 = state.terminals.seed_demo_tab("P1", b"p1\r\n");
    let p2 = state.terminals.seed_demo_tab("P2", b"p2\r\n");
    let c1 = state.terminals.seed_demo_tab("C1", b"c1\r\n");
    let c2 = state.terminals.seed_demo_tab("C2", b"c2\r\n");
    let g1 = state.terminals.seed_demo_tab("G1", b"g1\r\n");
    let p2_child = state.terminals.seed_demo_tab("P2C", b"p2c\r\n");
    let orphan = state.terminals.seed_demo_tab("Orphan", b"o\r\n");

    for (tid, sid, parent) in [
        (&p1, "sess-p1", None),
        (&p2, "sess-p2", None),
        (&c1, "sess-c1", Some((&p1, "sess-p1"))),
        (&c2, "sess-c2", Some((&p1, "sess-p1"))),
        (&g1, "sess-g1", Some((&c1, "sess-c1"))),
        (&p2_child, "sess-p2c", Some((&p2, "sess-p2"))),
        (&orphan, "sess-orphan", Some((&p1, "sess-gone"))),
    ] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
            if let Some((ptid, psid)) = parent {
                t.handoff_parent = Some(TerminalHandoffParent {
                    terminal_id: if *tid == orphan {
                        "term-gone".into()
                    } else {
                        ptid.clone()
                    },
                    session_id: Some(psid.into()),
                    notify_on_settle: false,
                });
            }
        }
    }

    let send_close = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. Child cannot close primary parent (even with force: true).
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": c1,
            "targetTerminalId": p1,
            "force": true,
        }),
    );
    assert!(!r.ok);
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("primary session"))
    );

    // 2. Primary P1 cannot close another primary P2 (even with force: true).
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": p1,
            "targetTerminalId": p2,
            "force": true,
        }),
    );
    assert!(!r.ok);
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("primary session"))
    );

    // 3. Sibling C1 cannot close sibling C2 (even with force: true).
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": c1,
            "targetTerminalId": c2,
            "force": true,
        }),
    );
    assert!(!r.ok);
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("descendant sub-sessions"))
    );

    // 4. Primary P1 cannot close P2's child while P2 is open (even with force: true).
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": p1,
            "targetTerminalId": p2_child,
            "force": true,
        }),
    );
    assert!(!r.ok);
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("descendant sub-sessions"))
    );

    // 5. Missing caller identifiers fail closed.
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "projectKey": proj_key,
            "targetTerminalId": c2,
        }),
    );
    assert!(!r.ok);
    assert!(
        r.error
            .as_deref()
            .is_some_and(|e| e.contains("caller session ownership"))
    );

    // 6. Primary P1 CAN close its grandchild (G1 -> C1 -> P1).
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": p1,
            "targetTerminalId": g1,
        }),
    );
    assert!(r.ok, "unexpected error: {:?}", r.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == g1));

    // 7. Primary P1 CAN close an orphaned sub-session whose parent terminal is no longer open.
    let r = send_close(
        &mut state,
        json!({
            "type": "session_close",
            "sourceTerminalId": p1,
            "targetTerminalId": orphan,
        }),
    );
    assert!(r.ok, "unexpected error: {:?}", r.error);
    assert!(!state.terminals.tabs.iter().any(|t| t.id == orphan));

    assert!(state.terminals.tabs.iter().any(|t| t.id == p1));
    assert!(state.terminals.tabs.iter().any(|t| t.id == p2));
    assert!(state.terminals.tabs.iter().any(|t| t.id == c1));
    assert!(state.terminals.tabs.iter().any(|t| t.id == c2));
    assert!(state.terminals.tabs.iter().any(|t| t.id == p2_child));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn cli_project_claims_acquire_conflict_auto_claim_settle_and_close_release() {
    use std::sync::mpsc;

    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::project_claims::read_project_claims_file;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("claims-ipc-data");
    let proj_dir = temp_dir("claims ipc proj café");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let t1 = state.terminals.seed_demo_tab("agent", b"1\r\n");
    let t2 = state.terminals.seed_demo_tab("agent", b"2\r\n");
    for (tid, title) in [(&t1, "Backend"), (&t2, "Frontend")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.title = title.into();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(format!("sess-{tid}")),
                session_file: None,
            };
        }
    }

    // t1 acquires explicit claim on src/auth.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t1,
            "paths": ["src/auth"],
            "reason": "Refactor auth",
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "unexpected error: {:?}", resp.error);
    assert!(
        read_project_claims_file(&events_dir, &proj_key)
            .unwrap()
            .is_some_and(|c| c.len() == 1)
    );

    // claims_list returns t1's claim.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_list",
            "terminalId": t2,
        }),
        reply_tx: tx,
    });
    let list_resp = rx.recv().unwrap();
    assert!(list_resp.ok);
    assert_eq!(
        list_resp.data.unwrap()["claims"].as_array().unwrap().len(),
        1
    );

    // Actual escaping symlink and dangling symlink are rejected.
    #[cfg(unix)]
    {
        let outside = temp_dir("claims-outside");
        let outside_file = outside.join("secret.rs");
        fs::write(&outside_file, "secret").unwrap();
        let src_dir = proj_dir.join("src");
        fs::create_dir_all(&src_dir).unwrap();
        let _ = std::os::unix::fs::symlink(&outside_file, src_dir.join("escape_link.rs"));
        let _ = std::os::unix::fs::symlink(
            outside.join("nonexistent.rs"),
            src_dir.join("dangling_link.rs"),
        );

        for bad in ["src/escape_link.rs", "src/dangling_link.rs"] {
            let (tx, rx) = mpsc::channel();
            state.handle_cli_command(PendingCliCommand {
                command: json!({
                    "type": "claims_acquire",
                    "terminalId": t2,
                    "paths": [bad],
                }),
                reply_tx: tx,
            });
            assert!(
                !rx.recv().unwrap().ok,
                "expected symlink rejection for {bad}"
            );
        }
        let _ = fs::remove_dir_all(&outside);
    }

    // Malformed non-array paths on claims_release is rejected without releasing t1's claim.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_release",
            "terminalId": t1,
            "paths": "src/auth",
        }),
        reply_tx: tx,
    });
    assert!(!rx.recv().unwrap().ok);
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/auth/jwt.rs")
            .is_some()
    );

    // t2 conflicts on overlapping path.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t2,
            "paths": ["src/auth/jwt.rs"],
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(!resp.ok);
    let data = resp.data.unwrap();
    assert_eq!(data["conflict"], true);
    assert_eq!(data["heldByTerminalId"], t1);

    // Symlink/traversal escape rejected.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t2,
            "paths": ["../escape.rs"],
        }),
        reply_tx: tx,
    });
    assert!(!rx.recv().unwrap().ok);

    // ToolEnd auto-claims src/ui.rs for t2; AgentSettled releases auto-claim only.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t2.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit".into(),
            ok: true,
            path: Some("src/ui.rs".into()),
        },
    });
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/ui.rs")
            .is_some_and(|c| c.owner_terminal_id == t2 && c.auto_acquired)
    );

    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t2.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/ui.rs")
            .is_none()
    );
    // t1 explicit claim still held.
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/auth/jwt.rs")
            .is_some_and(|c| c.owner_terminal_id == t1 && !c.auto_acquired)
    );

    // Exited terminal cannot acquire claims.
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t2) {
        t.exited_code = Some(0);
    }
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t2,
            "paths": ["src/other.rs"],
        }),
        reply_tx: tx,
    });
    assert!(!rx.recv().unwrap().ok);

    // claims_release frees t1's explicit claim and deletes snapshot.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_release",
            "terminalId": t1,
            "paths": ["src/auth"],
        }),
        reply_tx: tx,
    });
    let rel_resp = rx.recv().unwrap();
    assert!(rel_resp.ok);
    assert_eq!(rel_resp.data.unwrap()["released"], 1);
    assert!(
        read_project_claims_file(&events_dir, &proj_key)
            .unwrap()
            .is_none()
    );

    // Closing project releases any remaining claims and deletes snapshot.
    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t1,
            "paths": ["src/reopen.rs"],
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);
    state.close_project_confirmed(0);
    assert!(
        state
            .plan_board_ui
            .project_claims
            .list_for_project(&proj_key)
            .is_empty()
    );
    assert!(
        read_project_claims_file(&events_dir, &proj_key)
            .unwrap()
            .is_none()
    );

    // Crash-restart reap removes stale snapshot for a reopened project when in-memory registry is empty.
    selt_shared::project_claims::write_project_claims_file(
        &events_dir,
        &proj_key,
        &[selt_shared::project_claims::ProjectPathClaim {
            owner_terminal_id: "term-dead".into(),
            owner_run_id: None,
            owner_title: "Dead".into(),
            project_key: proj_key.clone(),
            paths: vec!["src/stale.rs".into()],
            reason: None,
            acquired_at_ms: 1,
            auto_acquired: false,
        }],
    )
    .unwrap();
    state.reap_stale_project_claims_ordered();
    assert!(
        read_project_claims_file(&events_dir, &proj_key)
            .unwrap()
            .is_none()
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn collab_phase3_plan_lifecycle_redaction_corrupt_guard_pause_and_ui() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;

    let data_dir = temp_dir("collab-p3-data");
    let proj_dir = temp_dir("collab-p3-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(
        proj_dir.join("PLAN.md"),
        "## Plan\n- [ ] Build invoice API `src/invoices.rs`\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let t1 = state.terminals.seed_demo_tab("Backend", b"ready\r\n");
    let t2 = state.terminals.seed_demo_tab("Reviewer", b"ready\r\n");
    for (tid, sid) in [(&t1, "sess-1"), (&t2, "sess-2")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let send_cmd = |state: &mut AppState, command: serde_json::Value| {
        let (tx, rx) = std::sync::mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. SecretVault redaction on board_post and session_send.
    let raw_secret = "sk-live-super-secret-999999";
    let _ = state
        .secret_vault
        .store("api_key", "test", raw_secret, selt_shared::now_ms());
    let post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t1,
            "topic": "api.invoices",
            "kind": "contract",
            "message": format!("POST /invoices uses {raw_secret}"),
        }),
    );
    assert!(post.ok, "board_post failed: {:?}", post.error);
    assert!(!state.plan_board_ui.board_notes[0].body.contains(raw_secret));

    let msg_resp = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": t1,
            "targetTerminalId": t2,
            "message": format!("Check token {raw_secret}"),
        }),
    );
    assert!(msg_resp.ok, "session_send failed: {:?}", msg_resp.error);
    let inbox_t2 = drain_session_inbox(&events_dir, &t2, "reviewer");
    assert!(inbox_t2.iter().all(|m| !m.body.contains(raw_secret)));
    assert!(
        state
            .plan_board_ui
            .peer_exchanges
            .iter()
            .all(|e| !e.summary.contains(raw_secret))
    );

    // 2. CAS conflict on board_post.
    let conflict = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t1,
            "topic": "api.invoices",
            "expectedRevision": 99,
            "message": "stale overwrite",
        }),
    );
    assert!(!conflict.ok);
    assert_eq!(conflict.data.unwrap()["conflict"], true);

    // 3. Plan task claim acquires Phase 2 claim & blocks t2.
    let claim1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t1,
            "sourceSessionId": "sess-1",
            "taskIndex": 0,
        }),
    );
    assert!(claim1.ok, "plan_task_claim failed: {:?}", claim1.error);
    assert!(
        state
            .plan_board_ui
            .project_claims
            .list_for_project(&proj_key)
            .iter()
            .any(|c| c.owner_terminal_id == t1)
    );
    let claim2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t2,
            "taskIndex": 0,
        }),
    );
    assert!(!claim2.ok);
    assert_eq!(
        state.plan_board_ui.tasks[0].owner_terminal_id.as_deref(),
        Some(t1.as_str())
    );

    // 4. Submit review releases file claim and pings reviewer.
    let submit = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t1,
            "taskIndex": 0,
            "reviewerTerminalId": t2,
            "summary": "Ready for diff review",
        }),
    );
    assert!(submit.ok, "submit_review failed: {:?}", submit.error);
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Review);
    assert!(
        state
            .plan_board_ui
            .project_claims
            .list_for_project(&proj_key)
            .is_empty()
    );

    // 5. Reopen -> Blocked (shows in attention) -> Done (persists to PLAN.md).
    let reopen = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t2,
            "taskIndex": 0,
            "outcome": "reopen",
            "message": "Handle empty invoice lines",
        }),
    );
    assert!(reopen.ok);
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Active);

    let blocked = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t1,
            "taskIndex": 0,
            "outcome": "blocked",
            "reason": "Waiting on tax rule",
        }),
    );
    assert!(blocked.ok);
    let attn = crate::notifications::collect_attention_entries(&state);
    assert!(
        attn.iter()
            .any(|a| a.summary.contains("Waiting on tax rule"))
    );

    // 6. Pause collaboration blocks session_send and suppresses board_post broadcast.
    state.toggle_collab_paused_for_active_project();
    assert!(state.is_collab_paused(&proj_key));
    let paused_send = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": t1,
            "targetTerminalId": t2,
            "message": "Should be paused",
        }),
    );
    assert!(!paused_send.ok);
    let paused_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t1,
            "topic": "paused.note",
            "message": "Saved without broadcast",
        }),
    );
    assert!(paused_post.ok);
    assert_eq!(paused_post.data.unwrap()["broadcastSuppressed"], true);
    state.toggle_collab_paused_for_active_project();

    // 7. Complete as Done persists [x] in PLAN.md.
    let done = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t2,
            "taskIndex": 0,
            "outcome": "done",
        }),
    );
    assert!(done.ok);
    let plan_md = fs::read_to_string(proj_dir.join("PLAN.md")).unwrap();
    assert!(plan_md.contains("- [x] Build invoice API"));

    // 8. Rune UI checks: owner pill focuses t1, peer exchange renders, Shared Notes hides when cleared.
    state.plan_board_ui.tasks[0].state = PlanTaskState::Review;
    state.plan_board_ui.tasks[0].owner_terminal_id = Some(t1.clone());
    let mut rt = test_runtime_with(state);
    rt.update(|s, _| {
        s.open_plan_board_panel();
        s.terminals.activate_by_id(&t2);
    });
    rt.frame(1.0 / 60.0);
    // Auto-select lands on Tasks.
    assert!(rt.presented("plan-task-owner-0").is_some());
    rt.click("plan-task-owner-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.terminals.active_tab().map(|t| t.id.as_str()),
        Some(t1.as_str())
    );
    rt.click("plan-tab-notes");
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan-notes-header").is_some());
    assert!(rt.find("plan-notes-clear-all").is_some());
    rt.click("plan-notes-clear-all");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.plan_board_ui.board_notes.is_empty());
    assert!(rt.find("plan-notes-clear-all").is_none());
    rt.click("plan-tab-messages");
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("plan-message-0").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn corrupt_board_notes_file_refuses_writes_and_shows_ui_banner() {
    use selt_runtime::cli_server::PendingCliCommand;
    use serde_json::json;

    let data_dir = temp_dir("corrupt-notes-data");
    let proj_dir = temp_dir("corrupt-notes-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let notes_path = state
        .plan_board_ui
        .board_notes_store
        .as_ref()
        .unwrap()
        .notes_path(&proj_key)
        .unwrap();
    fs::create_dir_all(notes_path.parent().unwrap()).unwrap();
    fs::write(&notes_path, b"{corrupt json").unwrap();
    state.plan_board_ui.loaded_note_projects.remove(&proj_key);

    let (tx, rx) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "topic": "api",
            "message": "must not overwrite",
        }),
        reply_tx: tx,
    });
    assert!(!rx.recv().unwrap().ok);
    assert_eq!(fs::read(&notes_path).unwrap(), b"{corrupt json");

    let (tx_del, rx_del) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_delete",
            "topic": "api",
        }),
        reply_tx: tx_del,
    });
    assert!(!rx_del.recv().unwrap().ok);
    assert_eq!(fs::read(&notes_path).unwrap(), b"{corrupt json");

    let mut rt = test_runtime_with(state);
    rt.state.open_plan_board_panel();
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("plan-notes-load-error").is_some());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn collab_auto_cleanup_clears_agent_notes_preserving_human_notes_and_sessions() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus};
    use selt_shared::session_inbox::drain_session_inbox;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;

    let data_dir = temp_dir("collab-autoclean-data");
    let proj_dir = temp_dir("collab-autoclean-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    let events_dir = state.terminals.events_dir().unwrap().clone();

    let t1 = state.terminals.seed_demo_tab("Coordinator", b"c\r\n");
    let t2 = state.terminals.seed_demo_tab("Worker 1", b"w1\r\n");
    let t3 = state.terminals.seed_demo_tab("Worker 2", b"w2\r\n");
    for (tid, sid) in [(&t1, "sess-1"), (&t2, "sess-2"), (&t3, "sess-3")] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
        state.plan_board_ui.board_sessions.push(BoardSessionEntry {
            terminal_id: tid.clone(),
            project_key: proj_key.clone(),
            session_id: Some(sid.into()),
            title: tid.clone(),
            parent_terminal_id: (*tid != t1).then(|| t1.clone()),
            task_text: None,
            paths: Vec::new(),
            status: BoardSessionStatus::Working,
            waiting_on_tasks: Vec::new(),
            messageable: true,
        });
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t2) {
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t1.clone(),
            session_id: Some("sess-1".into()),
            notify_on_settle: true,
        });
    }

    // Worker posts an agent-authored note; human posts a manual note.
    let (tx, rx) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "sourceTerminalId": t2,
            "sourceSessionId": "sess-2",
            "topic": "api.contract",
            "kind": "contract",
            "message": "returns { id }",
            "broadcast": false,
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);

    state.plan_board_ui.new_note_input.text = "human: keep this note".into();
    state.submit_human_board_note();
    assert_eq!(state.plan_board_ui.board_notes.len(), 2);
    // Drain the human note broadcast so worker settle notifications aren't blocked by unread inbox.
    for tid in [&t1, &t2, &t3] {
        let _ = drain_session_inbox(&events_dir, tid, "human-note");
    }

    // Worker 1 acquires an auto file claim via edit.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t2.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit".into(),
            ok: true,
            path: Some("src/worker.rs".into()),
        },
    });
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/worker.rs")
            .is_some_and(|c| c.owner_terminal_id == t2 && c.auto_acquired)
    );

    // 1. Coordinator settles while workers are still active -> no cleanup.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t1.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert_eq!(state.plan_board_ui.board_notes.len(), 2);
    assert_eq!(
        state.effective_board_sessions_for_project(&proj_key).len(),
        3
    );

    // 2. Worker 1 settles -> auto file claim released, notifies coordinator (armed), Worker 2 still working -> no note cleanup.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t2.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/worker.rs")
            .is_none()
    );
    assert_eq!(state.plan_board_ui.board_notes.len(), 2);

    // 3. Worker 2 settles -> coordinator still has unread HandoffCompleted inbox -> no note cleanup.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t3.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });
    assert_eq!(state.plan_board_ui.board_notes.len(), 2);

    // 4. Coordinator consumes inbox, starts again, then settles -> agent notes cleaned, human notes & Done sessions preserved.
    let _ = drain_session_inbox(&events_dir, &t1, "coord");
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t1.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentStart {
            run_id: Some("r2".into()),
        },
    });
    assert!(
        state
            .effective_board_sessions_for_project(&proj_key)
            .iter()
            .any(|s| s.terminal_id == t1)
    );
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t1.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettled {
            outcome: Some("success".into()),
            critical_class: None,
        },
    });

    assert_eq!(state.plan_board_ui.board_notes.len(), 1);
    assert_eq!(state.plan_board_ui.board_notes[0].topic, "human");
    assert_eq!(
        state.plan_board_ui.board_notes[0].author_title.as_deref(),
        Some("You")
    );
    // Sessions stay visible as Done and all tabs remain open.
    assert_eq!(state.plan_board_ui.board_sessions.len(), 3);
    assert!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .all(|s| s.status == BoardSessionStatus::Done)
    );
    assert_eq!(
        state.effective_board_sessions_for_project(&proj_key).len(),
        3
    );
    for tid in [&t1, &t2, &t3] {
        assert!(state.terminals.tabs.iter().any(|t| t.id == *tid));
    }

    // Reload from disk confirms agent note was persisted as deleted.
    let reloaded_notes = state
        .plan_board_ui
        .board_notes_store
        .as_ref()
        .unwrap()
        .load(&proj_key)
        .unwrap();
    assert_eq!(reloaded_notes.len(), 1);
    assert_eq!(reloaded_notes[0].topic, "human");

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn clear_done_button_closes_finished_tabs_and_cleans_session_artifacts() {
    use selt_runtime::plan_board::{BoardNote, BoardSessionEntry, BoardSessionStatus};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    let data_dir = temp_dir("clear-done-close-data");
    let proj_dir = temp_dir("clear-done-close-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_main = state.terminals.seed_demo_tab("Main", b"m\r\n");
    let t_main2 = state.terminals.seed_demo_tab("Main 2", b"m2\r\n");
    let t_done1 = state.terminals.seed_demo_tab("Done 1", b"d1\r\n");
    let t_work = state.terminals.seed_demo_tab("Working", b"w\r\n");

    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t_main2) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some(format!("sess-{t_main2}")),
            session_file: None,
        };
    }

    for (tid, status, is_child) in [
        (&t_main, BoardSessionStatus::Done, false),
        (&t_done1, BoardSessionStatus::Done, true),
        (&t_work, BoardSessionStatus::Working, true),
    ] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(format!("sess-{tid}")),
                session_file: None,
            };
            if is_child {
                t.handoff_parent = Some(TerminalHandoffParent {
                    terminal_id: t_main.clone(),
                    session_id: Some(format!("sess-{t_main}")),
                    notify_on_settle: false,
                });
            }
        }
        state.plan_board_ui.board_sessions.push(BoardSessionEntry {
            terminal_id: tid.clone(),
            project_key: proj_key.clone(),
            session_id: Some(format!("sess-{tid}")),
            title: tid.clone(),
            parent_terminal_id: is_child.then(|| t_main.clone()),
            task_text: None,
            paths: Vec::new(),
            status,
            waiting_on_tasks: Vec::new(),
            messageable: true,
        });
    }

    // Seed notes (one from t_done1, one from t_work, one human) and peer messages.
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "note-done".into(),
        project_key: proj_key.clone(),
        topic: "done-topic".into(),
        kind: None,
        revision: 1,
        body: "from done1".into(),
        author_terminal_id: Some(t_done1.clone()),
        author_session_id: Some(format!("sess-{t_done1}")),
        author_title: Some("Done 1".into()),
        updated_at_ms: 1,
    });
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "note-work".into(),
        project_key: proj_key.clone(),
        topic: "work-topic".into(),
        kind: None,
        revision: 1,
        body: "from work".into(),
        author_terminal_id: Some(t_work.clone()),
        author_session_id: Some(format!("sess-{t_work}")),
        author_title: Some("Working".into()),
        updated_at_ms: 1,
    });
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "note-human".into(),
        project_key: proj_key.clone(),
        topic: "human-topic".into(),
        kind: None,
        revision: 1,
        body: "keep me".into(),
        author_terminal_id: None,
        author_session_id: None,
        author_title: Some("You".into()),
        updated_at_ms: 1,
    });
    state.record_peer_exchange(crate::plan_board_panel::PeerExchangeEvent::new(
        proj_key.clone(),
        Some(t_done1.clone()),
        "Done 1".into(),
        t_main.clone(),
        "Main".into(),
        "old exchange",
    ));

    // First click closes only finished sub-session (t_done1) while keeping primaries (t_main, t_main2) and working child (t_work) open.
    let mut rt = test_runtime_with(state);
    rt.update(|s, _| s.open_plan_board_on_tab(crate::plan_board_panel::PlanBoardTab::Sessions));
    rt.frame(1.0 / 60.0);
    assert!(rt.find("plan-sessions-clear-done").is_some());
    rt.click("plan-sessions-clear-done");
    rt.frame(1.0 / 60.0);

    assert!(rt.state.terminals.tabs.iter().any(|t| t.id == t_main));
    assert!(rt.state.terminals.tabs.iter().any(|t| t.id == t_main2));
    assert!(!rt.state.terminals.tabs.iter().any(|t| t.id == t_done1));
    assert!(rt.state.terminals.tabs.iter().any(|t| t.id == t_work));
    let visible = rt.state.effective_board_sessions_for_project(&proj_key);
    assert_eq!(visible.len(), 3);
    let visible_ids: Vec<&str> = visible.iter().map(|s| s.terminal_id.as_str()).collect();
    assert_eq!(
        visible_ids,
        vec![t_main.as_str(), t_main2.as_str(), t_work.as_str()]
    );
    assert_eq!(visible[2].status, BoardSessionStatus::Working);
    assert!(rt.state.plan_board_ui.peer_exchanges.is_empty());
    let remaining_note_ids: Vec<&str> = rt
        .state
        .plan_board_ui
        .board_notes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(remaining_note_ids, vec!["note-work", "note-human"]);

    // Mark t_work Done and click Clear done again; t_work closes and its note is removed while both primary sessions and human note remain.
    rt.update(|s, _| {
        if let Some(entry) = s
            .plan_board_ui
            .board_sessions
            .iter_mut()
            .find(|e| e.terminal_id == t_work)
        {
            entry.status = BoardSessionStatus::Done;
        }
    });
    rt.frame(1.0 / 60.0);
    rt.click("plan-sessions-clear-done");
    rt.frame(1.0 / 60.0);

    assert!(!rt.state.terminals.tabs.iter().any(|t| t.id == t_work));
    assert!(rt.state.terminals.tabs.iter().any(|t| t.id == t_main));
    assert!(rt.state.terminals.tabs.iter().any(|t| t.id == t_main2));
    let remaining_sessions = rt.state.effective_board_sessions_for_project(&proj_key);
    let remaining_ids: Vec<&str> = remaining_sessions
        .iter()
        .map(|s| s.terminal_id.as_str())
        .collect();
    assert_eq!(remaining_ids, vec![t_main.as_str(), t_main2.as_str()]);
    assert!(rt.find("plan-sessions-clear-done").is_none());
    assert!(rt.find("plan-sessions-tree").is_some());
    let remaining_note_ids: Vec<&str> = rt
        .state
        .plan_board_ui
        .board_notes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(remaining_note_ids, vec!["note-human"]);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn collab_grace_wake_explicit_claims_corrupt_guard_and_exit_close_cleanup() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;
    use std::sync::Arc;

    let data_dir = temp_dir("collab-audit-data");
    let proj_dir = temp_dir("collab-audit-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.bg_wake = Some(Arc::new(|| {}));
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t1 = state.terminals.seed_demo_tab("Coord", b"c\r\n");
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t1) {
        t.project_key = proj_key.clone();
        t.kind = TerminalTabKind::Agent {
            session_id: Some("sess-c".into()),
            session_file: None,
        };
    }

    // Explicit file claim + agent-authored note.
    let (tx, rx) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "claims_acquire",
            "terminalId": t1,
            "paths": ["src/explicit.rs"],
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);

    let (tx, rx) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "sourceTerminalId": t1,
            "sourceSessionId": "sess-c",
            "topic": "audit",
            "message": "temp agent note",
            "broadcast": false,
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);
    assert_eq!(state.plan_board_ui.board_notes.len(), 1);

    // 1. Grace window blocks cleanup and exposes a wake delay; expiring it triggers cleanup
    //    while preserving the explicit file claim.
    state.arm_collab_grace(&proj_key);
    assert!(state.next_collab_grace_delay().is_some());
    assert!(!state.maybe_cleanup_finished_project_collaboration(&proj_key));
    assert_eq!(state.plan_board_ui.board_notes.len(), 1);

    state.plan_board_ui.collab_grace_until.insert(
        proj_key.clone(),
        std::time::Instant::now() - std::time::Duration::from_millis(10),
    );
    assert!(state.poll_block_f_workflows());
    assert!(state.next_collab_grace_delay().is_none());
    assert!(state.plan_board_ui.board_notes.is_empty());
    assert!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "src/explicit.rs")
            .is_some()
    );

    // 2. Corrupt notes guard blocks auto-cleanup.
    let (tx, rx) = std::sync::mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "sourceTerminalId": t1,
            "sourceSessionId": "sess-c",
            "topic": "keep-on-corrupt",
            "message": "do not wipe",
            "broadcast": false,
        }),
        reply_tx: tx,
    });
    assert!(rx.recv().unwrap().ok);
    state
        .plan_board_ui
        .board_notes_load_errors
        .insert(proj_key.clone(), "corrupt".into());
    assert!(!state.maybe_cleanup_finished_project_collaboration(&proj_key));
    assert_eq!(state.plan_board_ui.board_notes.len(), 1);
    state
        .plan_board_ui
        .board_notes_load_errors
        .remove(&proj_key);

    // 3. Non-handoff tab exit triggers agent-note and peer_exchange auto-cleanup even without a board_sessions entry.
    state.record_peer_exchange(crate::plan_board_panel::PeerExchangeEvent::new(
        proj_key.clone(),
        Some(t1.clone()),
        "Coord".into(),
        "term-other".into(),
        "Other".into(),
        "cleanup me",
    ));
    state.poll_exited_handoff_children();
    if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == t1) {
        t.exited_code = Some(0);
    }
    state.poll_exited_handoff_children();
    assert!(state.plan_board_ui.board_notes.is_empty());
    assert!(state.plan_board_ui.peer_exchanges.is_empty());

    // 4. Closing project cleans collab_grace_until.
    state.arm_collab_grace(&proj_key);
    if let Some(idx) = state
        .workspace
        .projects()
        .iter()
        .position(|p| p.storage_key == proj_key)
    {
        state.close_project_confirmed(idx);
    }
    assert!(
        !state
            .plan_board_ui
            .collab_grace_until
            .contains_key(&proj_key)
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_messages_and_tasks_can_be_deleted_and_cleared_individually_and_in_bulk() {
    use selt_runtime::plan_board::BoardNote;
    use selt_terminal::state::TerminalTabKind;

    let data_dir = temp_dir("plan-delete-data");
    let proj_dir = temp_dir("plan-delete-proj");
    fs::write(
        proj_dir.join("PLAN.md"),
        "## Roadmap\nIntro prose stays.\n- [x] Done task\n- [ ] Keep task\n- [ ] Delete task\nOutro prose stays.\n",
    )
    .unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();
    state.refresh_plan_board();
    assert_eq!(state.plan_board_ui.tasks.len(), 3);

    let t1 = state.terminals.seed_demo_tab("A", b"a\r\n");
    let t2 = state.terminals.seed_demo_tab("B", b"b\r\n");
    let t3 = state.terminals.seed_demo_tab("C", b"c\r\n");
    for tid in [&t1, &t2, &t3] {
        if let Some(t) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            t.project_key = proj_key.clone();
            t.kind = TerminalTabKind::Agent {
                session_id: Some(format!("sess-{tid}")),
                session_file: None,
            };
        }
    }

    // Seed messages and notes.
    state.record_peer_exchange(crate::plan_board_panel::PeerExchangeEvent::new(
        proj_key.clone(),
        Some(t1.clone()),
        "A".into(),
        t2.clone(),
        "B".into(),
        "msg-1",
    ));
    state.record_peer_exchange(crate::plan_board_panel::PeerExchangeEvent::new(
        proj_key.clone(),
        Some(t2.clone()),
        "B".into(),
        t3.clone(),
        "C".into(),
        "msg-2",
    ));
    state.record_peer_exchange(crate::plan_board_panel::PeerExchangeEvent::new(
        proj_key.clone(),
        Some(t2.clone()),
        "B".into(),
        t3.clone(),
        "C".into(),
        "msg-3",
    ));
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "n-t1".into(),
        project_key: proj_key.clone(),
        topic: "t1".into(),
        kind: None,
        revision: 1,
        body: "by t1".into(),
        author_terminal_id: Some(t1.clone()),
        author_session_id: Some(format!("sess-{t1}")),
        author_title: Some("A".into()),
        updated_at_ms: 1,
    });
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "n-t2".into(),
        project_key: proj_key.clone(),
        topic: "t2".into(),
        kind: None,
        revision: 1,
        body: "by t2".into(),
        author_terminal_id: Some(t2.clone()),
        author_session_id: Some(format!("sess-{t2}")),
        author_title: Some("B".into()),
        updated_at_ms: 1,
    });
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "n-human".into(),
        project_key: proj_key.clone(),
        topic: "human".into(),
        kind: None,
        revision: 1,
        body: "keep".into(),
        author_terminal_id: None,
        author_session_id: None,
        author_title: Some("You".into()),
        updated_at_ms: 1,
    });

    // Mark t2 Working so closing t1 only cleans t1's artifacts (not the whole project).
    state
        .plan_board_ui
        .board_sessions
        .push(selt_runtime::plan_board::BoardSessionEntry {
            terminal_id: t2.clone(),
            project_key: proj_key.clone(),
            session_id: Some(format!("sess-{t2}")),
            title: "B".into(),
            parent_terminal_id: None,
            task_text: None,
            paths: Vec::new(),
            status: selt_runtime::plan_board::BoardSessionStatus::Working,
            waiting_on_tasks: Vec::new(),
            messageable: true,
        });

    // Closing t1 removes msg-1 and n-t1, preserving unrelated messages/notes for active t2.
    let idx_t1 = state
        .terminals
        .tabs
        .iter()
        .position(|t| t.id == t1)
        .unwrap();
    state.close_terminal_tab_by_index(idx_t1);
    assert_eq!(state.plan_board_ui.peer_exchanges.len(), 2);
    assert!(
        state
            .plan_board_ui
            .peer_exchanges
            .iter()
            .all(|e| e.summary != "msg-1")
    );
    let note_ids: Vec<&str> = state
        .plan_board_ui
        .board_notes
        .iter()
        .map(|n| n.id.as_str())
        .collect();
    assert_eq!(note_ids, vec!["n-t2", "n-human"]);

    let mut rt = test_runtime_with(state);
    rt.update(|s, _| s.open_plan_board_on_tab(crate::plan_board_panel::PlanBoardTab::Messages));
    rt.frame(1.0 / 60.0);
    // Dismiss one message individually, then Clear all.
    rt.click("plan-message-dismiss-0");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.peer_exchanges.len(), 1);
    rt.click("plan-messages-clear-all");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.plan_board_ui.peer_exchanges.is_empty());

    // Tasks tab: delete one, clear done, clear all (and verify PLAN.md prose stays intact).
    rt.update(|s, _| s.open_plan_board_on_tab(crate::plan_board_panel::PlanBoardTab::Tasks));
    rt.frame(1.0 / 60.0);
    rt.click("plan-task-delete-2");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.tasks.len(), 2);
    let md_after_del = fs::read_to_string(proj_dir.join("PLAN.md")).unwrap();
    assert!(md_after_del.contains("Intro prose stays."));
    assert!(md_after_del.contains("Outro prose stays."));
    assert!(!md_after_del.contains("Delete task"));

    rt.click("plan-tasks-clear-done");
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.plan_board_ui.tasks.len(), 1);
    assert_eq!(rt.state.plan_board_ui.tasks[0].text, "Keep task");
    let md_after_done = fs::read_to_string(proj_dir.join("PLAN.md")).unwrap();
    assert!(!md_after_done.contains("Done task"));
    assert!(md_after_done.contains("Keep task"));

    rt.click("plan-tasks-clear-all");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.plan_board_ui.tasks.is_empty());
    let md_after_all = fs::read_to_string(proj_dir.join("PLAN.md")).unwrap();
    assert!(md_after_all.contains("Intro prose stays."));
    assert!(md_after_all.contains("Outro prose stays."));
    assert!(!md_after_all.contains("Keep task"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_dag_add_claim_next_wait_and_auto_unblock() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::BoardSessionStatus;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("dag-lifecycle-data");
    let proj_dir = temp_dir("dag-lifecycle-proj");

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t1 = state.terminals.seed_demo_tab("agent", b"w1\r\n");
    let t2 = state.terminals.seed_demo_tab("agent", b"w2\r\n");
    let t3 = state.terminals.seed_demo_tab("agent", b"w3\r\n");
    for (tid, sid) in [(&t1, "s1"), (&t2, "s2"), (&t3, "s3")] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. Cycle refusal
    let cycle_resp = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t1,
            "tasks": [
                { "id": "a", "text": "Task A", "dependsOn": ["b"] },
                { "id": "b", "text": "Task B", "dependsOn": ["a"] },
            ],
        }),
    );
    assert!(!cycle_resp.ok);

    // 2. Valid DAG with parallelWidth = 2
    let add_resp = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t1,
            "replace": true,
            "tasks": [
                { "id": "api", "text": "Build API", "paths": ["src/api.rs"] },
                { "id": "ui", "text": "Build UI", "paths": ["src/ui.rs"] },
                { "id": "wire", "text": "Wire API and UI", "paths": ["src/main.rs"], "dependsOn": ["api", "ui"] },
            ],
        }),
    );
    assert!(add_resp.ok, "{:?}", add_resp.error);
    let add_data = add_resp.data.unwrap();
    assert_eq!(add_data["readyCount"].as_u64(), Some(2));
    assert_eq!(add_data["parallelWidth"].as_u64(), Some(2));
    assert_eq!(add_data["recommendedWorkers"].as_u64(), Some(2));

    // 3. t1 and t2 claim the two ready tasks; t3 gets blockers
    let c1 = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim_next", "sourceTerminalId": t1, "sourceSessionId": "s1" }),
    );
    assert!(c1.ok);
    assert_eq!(c1.data.as_ref().unwrap()["claimed"].as_bool(), Some(true));
    assert_eq!(
        c1.data.as_ref().unwrap()["task"]["id"].as_str(),
        Some("api")
    );

    let c2 = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim_next", "sourceTerminalId": t2, "sourceSessionId": "s2" }),
    );
    assert!(c2.ok);
    assert_eq!(c2.data.as_ref().unwrap()["claimed"].as_bool(), Some(true));
    assert_eq!(c2.data.as_ref().unwrap()["task"]["id"].as_str(), Some("ui"));

    let c3 = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim_next", "sourceTerminalId": t3, "sourceSessionId": "s3" }),
    );
    assert!(c3.ok);
    let c3_data = c3.data.unwrap();
    assert_eq!(c3_data["claimed"].as_bool(), Some(false));
    assert_eq!(c3_data["allDone"].as_bool(), Some(false));
    assert_eq!(c3_data["remainingOpen"].as_u64(), Some(3));
    assert_eq!(c3_data["blockers"].as_array().unwrap().len(), 2);

    // 4. t3 waits on ["api", "ui"] -> enters StandBy
    let w_resp = send_cmd(
        &mut state,
        json!({ "type": "plan_task_wait", "sourceTerminalId": t3, "sourceSessionId": "s3", "taskIds": ["api", "ui"] }),
    );
    assert!(w_resp.ok, "{:?}", w_resp.error);
    assert_eq!(
        w_resp.data.as_ref().unwrap()["standBy"].as_bool(),
        Some(true)
    );
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t3)
            .unwrap()
            .status,
        BoardSessionStatus::StandBy
    );

    // Completing only "api" keeps t3 in StandBy (still waiting on "ui")
    let done_api = send_cmd(
        &mut state,
        json!({ "type": "plan_task_complete", "sourceTerminalId": t1, "taskId": "api", "outcome": "done" }),
    );
    assert!(done_api.ok, "{:?}", done_api.error);
    assert!(
        done_api.data.as_ref().unwrap()["unblockedTerminals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t3)
            .unwrap()
            .status,
        BoardSessionStatus::StandBy
    );

    // Completing "ui" wakes t3 with TaskUnblocked
    let done_ui = send_cmd(
        &mut state,
        json!({ "type": "plan_task_complete", "sourceTerminalId": t2, "taskId": "ui", "outcome": "done" }),
    );
    assert!(done_ui.ok, "{:?}", done_ui.error);
    let unblocked = done_ui.data.as_ref().unwrap()["unblockedTerminals"]
        .as_array()
        .unwrap();
    assert_eq!(unblocked.len(), 1);
    assert_eq!(unblocked[0].as_str(), Some(t3.as_str()));
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t3)
            .unwrap()
            .status,
        BoardSessionStatus::Working
    );
    let msgs = drain_session_inbox(&events_dir, &t3, "test");
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].kind, SessionInboxKind::TaskUnblocked);
    assert_eq!(msgs[0].topic.as_deref(), Some("ui"));
    assert_eq!(msgs[0].hop, 0);

    // alreadyDone race guard: waiting on completed tasks returns alreadyDone=true
    let w_done = send_cmd(
        &mut state,
        json!({ "type": "plan_task_wait", "sourceTerminalId": t3, "taskIds": ["api", "ui"] }),
    );
    assert!(w_done.ok);
    assert_eq!(
        w_done.data.as_ref().unwrap()["standBy"].as_bool(),
        Some(false)
    );
    assert_eq!(
        w_done.data.as_ref().unwrap()["alreadyDone"].as_bool(),
        Some(true)
    );
    assert_eq!(
        w_done.data.as_ref().unwrap()["readyCount"].as_u64(),
        Some(1)
    );

    // Verify project_has_active_collaboration stays true while t3 is active/StandBy
    assert!(state.project_has_active_collaboration(&proj_key));

    // Verify plan_task_add(replace=true) removes replaced task lines from PLAN.md on disk
    fs::write(
        proj_dir.join("PLAN.md"),
        "## Plan\n- [ ] Obsolete task [id:old]\n",
    )
    .unwrap();
    state.plan_board_ui.tasks.clear();
    state.refresh_plan_board();
    assert_eq!(state.plan_board_ui.tasks.len(), 1);
    let rep_resp = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t1,
            "replace": true,
            "tasks": [{ "id": "fresh", "text": "Fresh task" }],
        }),
    );
    assert!(rep_resp.ok, "{:?}", rep_resp.error);
    let md_after_replace = fs::read_to_string(proj_dir.join("PLAN.md")).unwrap();
    assert!(!md_after_replace.contains("Obsolete task"));
    assert!(md_after_replace.contains("Fresh task [id:fresh]"));
    state.refresh_plan_board();
    assert_eq!(state.plan_board_ui.tasks.len(), 1);
    assert_eq!(state.plan_board_ui.tasks[0].id.as_deref(), Some("fresh"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn standby_session_preserved_by_cleanup_clear_and_handoff_settle() {
    use selt_runtime::plan_board::{
        BoardNote, BoardNoteKind, BoardSessionEntry, BoardSessionStatus,
    };
    use selt_terminal::state::TerminalHandoffParent;

    let data_dir = temp_dir("standby-preserve-data");
    let proj_dir = temp_dir("standby-preserve-proj");

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_parent = state.terminals.seed_demo_tab("agent", b"parent\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"child\r\n");
    for (tid, sid) in [(&t_parent, "sp"), (&t_child, "sc")] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child) {
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("sp".into()),
            notify_on_settle: true,
        });
    }
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: t_child.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sc".into()),
        title: "StandBy Worker".into(),
        parent_terminal_id: Some(t_parent.clone()),
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::StandBy,
        waiting_on_tasks: vec!["api".into()],
        messageable: true,
    });
    state.plan_board_ui.board_notes.push(BoardNote {
        id: "n-sb".into(),
        project_key: proj_key.clone(),
        topic: "contract".into(),
        body: "keep me".into(),
        kind: Some(BoardNoteKind::Contract),
        revision: 1,
        author_terminal_id: Some(t_child.clone()),
        author_session_id: Some("sc".into()),
        author_title: Some("StandBy Worker".into()),
        updated_at_ms: 1,
    });

    let child_entry = state
        .plan_board_ui
        .board_sessions
        .iter()
        .find(|s| s.terminal_id == t_child)
        .unwrap()
        .clone();
    assert!(!state.can_clear_board_session(&child_entry));
    assert!(!state.maybe_cleanup_finished_project_collaboration(&proj_key));
    assert_eq!(state.plan_board_ui.board_notes.len(), 1);

    // Success settle while StandBy keeps StandBy and does NOT disarm notify_on_settle.
    assert!(!state.notify_handoff_parent_if_armed(&t_child, "success"));
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t_child)
            .unwrap()
            .status,
        BoardSessionStatus::StandBy
    );
    assert!(
        state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == t_child)
            .unwrap()
            .handoff_parent
            .as_ref()
            .unwrap()
            .notify_on_settle
    );

    // Non-success settle transitions to Failed and clears waiting_on_tasks.
    let _ = state.notify_handoff_parent_if_armed(&t_child, "error");
    let after_err = state
        .plan_board_ui
        .board_sessions
        .iter()
        .find(|s| s.terminal_id == t_child)
        .unwrap();
    assert_eq!(after_err.status, BoardSessionStatus::Failed);
    assert!(after_err.waiting_on_tasks.is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn handoff_guardrails_depth_cap_child_cap_and_path_conflict() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_terminal::state::TerminalHandoffParent;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("handoff-guardrails-data");
    let proj_dir = temp_dir("handoff-guardrails-proj");

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_root = state.terminals.seed_demo_tab("agent", b"root\r\n");
    let t_child1 = state.terminals.seed_demo_tab("agent", b"c1\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_root) {
        tab.project_key = proj_key.clone();
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: Some("root-s".into()),
            session_file: None,
        };
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child1) {
        tab.project_key = proj_key.clone();
        tab.kind = selt_terminal::state::TerminalTabKind::Agent {
            session_id: Some("c1-s".into()),
            session_file: None,
        };
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_root.clone(),
            session_id: None,
            notify_on_settle: true,
        });
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // Depth cap: child attempting nested handoff is rejected.
    let nested = send_cmd(
        &mut state,
        json!({
            "type": "handoff",
            "target": "agent",
            "terminalId": t_child1,
            "prompt": "spawn grandchild",
        }),
    );
    assert!(!nested.ok);
    assert!(nested.error.unwrap_or_default().contains("max depth 1"));

    // Path conflict before spawn.
    state
        .acquire_project_claims_for_terminal(
            &proj_key,
            &t_child1,
            "Child 1",
            &["src/shared.rs".to_string()],
            None,
        )
        .unwrap();
    let conflict = send_cmd(
        &mut state,
        json!({
            "type": "handoff",
            "target": "agent",
            "terminalId": t_root,
            "prompt": "edit shared",
            "paths": ["src/shared.rs"],
        }),
    );
    assert!(!conflict.ok);
    assert!(
        conflict.error.unwrap_or_default().contains("conflict"),
        "expected conflict error"
    );

    // No hardcoded live handoff worker cap: seeding 5 children still allows a 6th handoff.
    for i in 0..5 {
        let cid = state.terminals.seed_demo_tab("agent", b"child\r\n");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == cid) {
            tab.project_key = proj_key.clone();
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(format!("cap-child-{i}")),
                session_file: None,
            };
            tab.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: t_root.clone(),
                session_id: None,
                notify_on_settle: true,
            });
        }
    }
    let sixth = send_cmd(
        &mut state,
        json!({
            "type": "handoff",
            "target": "agent",
            "terminalId": t_root,
            "prompt": "sixth child",
        }),
    );
    let err = sixth.error.unwrap_or_default();
    assert!(
        sixth.ok || !err.to_ascii_lowercase().contains("cap"),
        "expected handoff beyond former cap not to be rejected by a worker cap, got {err:?}"
    );
    if !sixth.ok {
        assert!(
            err.contains("selt-agent binary"),
            "unexpected handoff failure in test env: {err:?}"
        );
    }

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_board_post_targeted_notify_terminals() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::drain_session_inbox;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("board-targeted-data");
    let proj_dir = temp_dir("board-targeted-proj");

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();

    let t_author = state.terminals.seed_demo_tab("agent", b"author\r\n");
    let t_target = state.terminals.seed_demo_tab("agent", b"target\r\n");
    let t_other = state.terminals.seed_demo_tab("agent", b"other\r\n");
    for (tid, sid) in [(&t_author, "sa"), (&t_target, "st"), (&t_other, "so")] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let (tx, rx) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_author,
            "topic": "api-contract",
            "kind": "contract",
            "message": "GET /health -> 200",
            "broadcast": false,
            "notifyTerminals": [t_target],
        }),
        reply_tx: tx,
    });
    let resp = rx.recv().unwrap();
    assert!(resp.ok, "{:?}", resp.error);
    let notified = resp.data.unwrap()["notifiedTerminals"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(notified.len(), 1);
    assert_eq!(notified[0].as_str(), Some(t_target.as_str()));

    assert_eq!(drain_session_inbox(&events_dir, &t_target, "test").len(), 1);
    assert!(drain_session_inbox(&events_dir, &t_other, "test").is_empty());
    assert!(drain_session_inbox(&events_dir, &t_author, "test").is_empty());

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn subagent_rejection_writes_decision_file_and_parent_claim_allows_own_child_and_handoff() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::subagent_wire::{
        SubagentDecisionRead, SubagentTaskFile, read_subagent_decision_file,
        write_subagent_task_file,
    };
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("claim-delegation-data");
    let proj_dir = temp_dir("claim-delegation-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_leader = state.terminals.seed_demo_tab("agent", b"leader\r\n");
    let t_other = state.terminals.seed_demo_tab("agent", b"other\r\n");
    for (tid, sid) in [(&t_leader, "sess-leader"), (&t_other, "sess-other")] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.project_key = proj_key.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    // Leader holds an explicit claim on packages/client (e.g., from plan_claim).
    state
        .acquire_project_claims_for_terminal(
            &proj_key,
            &t_leader,
            "Bench Leader",
            &["packages/client".to_string()],
            Some("plan task #2".to_string()),
        )
        .unwrap();

    // 1. Leader's own subagent bg-1 passes check_conflict within its parent's claim.
    assert!(
        state
            .plan_board_ui
            .project_claims
            .check_conflict(
                &proj_key,
                &t_leader,
                Some("bg-1"),
                &["packages/client".to_string()],
            )
            .is_ok()
    );

    // 2. Other tab's subagent bg-2 on packages/client is rejected immediately WITH a decision file.
    let task_file = SubagentTaskFile {
        version: 1,
        run_id: "bg-2".to_string(),
        task: "Edit client".to_string(),
        brief: "Edit client".to_string(),
        cwd: proj_dir.to_string_lossy().into_owned(),
        depth: 1,
        read_only: false,
        provider: "opencode-go".to_string(),
        model: "deepseek-v4.1-flash".to_string(),
        protocol: "openai-responses".to_string(),
        effort: "high".to_string(),
        permission_mode: "always".to_string(),
        paths: vec!["packages/client".to_string()],
        user_requested: false,
        parent_terminal_id: t_other.clone(),
        created_at: 12345,
        resume_run_id: None,
    };
    let task_fname = write_subagent_task_file(&events_dir, &task_file).unwrap();
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t_other.clone(),
        generation: 1,
        kind: SidecarEventKind::SubagentSpawn {
            run_id: "bg-2".to_string(),
            task_file: task_fname,
            user_requested: false,
        },
    });
    match read_subagent_decision_file(&events_dir, &t_other, "bg-2", Some(12345)) {
        SubagentDecisionRead::Rejected(reason) => {
            assert!(
                reason.contains("packages/client"),
                "unexpected rejection reason: {reason}"
            );
        }
        other => panic!("expected Rejected decision file, got {other:?}"),
    }

    // 3. Leader handing off packages/client passes conflict check and transfers claim to child tab;
    //    other tab attempting handoff on packages/client is rejected with Claim conflict.
    assert!(
        state
            .plan_board_ui
            .project_claims
            .check_conflict_for_handoff(
                &proj_key,
                Some(&t_leader),
                &["packages/client".to_string()],
            )
            .is_ok()
    );
    let child_tid = state.terminals.seed_demo_tab("agent", b"child\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == child_tid) {
        tab.project_key = proj_key.clone();
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-child".into()),
            session_file: None,
        };
    }
    let (_, carved) = state
        .acquire_project_claims_for_handoff(
            &proj_key,
            Some(&t_leader),
            &child_tid,
            "Client Worker",
            &["packages/client".to_string()],
            Some("handoff paths".to_string()),
        )
        .unwrap();
    assert_eq!(carved, vec!["packages/client".to_string()]);
    assert_eq!(
        state
            .plan_board_ui
            .project_claims
            .active_claim_owner_for_path(&proj_key, "packages/client/sdk.ts")
            .map(|c| c.owner_terminal_id.as_str()),
        Some(child_tid.as_str())
    );

    let (tx2, rx2) = mpsc::channel();
    state.handle_cli_command(PendingCliCommand {
        command: json!({
            "type": "handoff",
            "target": "agent",
            "prompt": "Conflicting handoff",
            "terminalId": t_other,
            "cwd": proj_dir.to_string_lossy(),
            "focus": false,
            "paths": ["packages/client"],
        }),
        reply_tx: tx2,
    });
    let resp2 = rx2.recv().unwrap();
    assert!(!resp2.ok);
    assert!(
        resp2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("Claim conflict"),
        "expected claim conflict, got {:?}",
        resp2.error
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn desktop_usage_rollup_sums_handoff_children_preserves_on_close_and_sends_usage_to_primary_only() {
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_shared::usage::UsageTotals;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use std::time::Instant;

    let data_dir = temp_dir("usage-rollup-data");
    let proj_dir = temp_dir("usage-rollup-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_leader = state.terminals.seed_demo_tab("agent", b"leader\r\n");
    let t_child = state.terminals.seed_demo_tab("agent", b"child\r\n");
    let t_peer = state.terminals.seed_demo_tab("agent", b"peer\r\n");
    for (tid, sid) in [
        (&t_leader, "sess-leader"),
        (&t_child, "sess-child"),
        (&t_peer, "sess-peer"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.project_key = proj_key.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    if let Some(child) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child) {
        child.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_leader.clone(),
            session_id: Some("sess-leader".into()),
            notify_on_settle: true,
        });
        child.settle_waiters.push(TerminalHandoffParent {
            terminal_id: t_peer.clone(),
            session_id: Some("sess-peer".into()),
            notify_on_settle: true,
        });
    }

    let mut leader_usage = UsageTotals::default();
    leader_usage.record_turn(1_000, 0, 0, 200, Some(0.01));
    let mut child_usage = UsageTotals::default();
    child_usage.record_turn(2_000, 500, 0, 400, Some(0.025));

    let ev_leader = SidecarEvent {
        terminal_id: t_leader.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("opencode-go/deepseek-v4.1-flash".into()),
            thinking_level: Some("high".into()),
            usage: None,
            usage_totals: Some(leader_usage),
            permissions: None,
        },
    };
    state.terminals.activity.apply_sidecar_event(&ev_leader);
    state.handle_sidecar_workflow_event(&ev_leader);

    let ev_child = SidecarEvent {
        terminal_id: t_child.clone(),
        generation: 1,
        kind: SidecarEventKind::AgentSettings {
            model: Some("openrouter/meta/muse-ember-1.1".into()),
            thinking_level: Some("high".into()),
            usage: None,
            usage_totals: Some(child_usage),
            permissions: None,
        },
    };
    state.terminals.activity.apply_sidecar_event(&ev_child);
    state.handle_sidecar_workflow_event(&ev_child);

    let (combined, children) = state.effective_usage_totals_for_terminal(&t_leader);
    assert_eq!(children, 1);
    assert_eq!(combined.input_tokens, 3_000);
    assert_eq!(combined.output_tokens, 600);
    assert_eq!(combined.cost_nano_usd, Some(35_000_000));

    // Settling notifies primary parent WITH usage, and peer waiter WITHOUT usage.
    assert!(state.notify_handoff_parent_if_armed(&t_child, "success"));
    let leader_msgs = drain_session_inbox(&events_dir, &t_leader, "test");
    assert_eq!(leader_msgs.len(), 1);
    assert_eq!(leader_msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(leader_msgs[0].usage, Some(child_usage));

    let peer_msgs = drain_session_inbox(&events_dir, &t_peer, "test");
    assert_eq!(peer_msgs.len(), 1);
    assert_eq!(peer_msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(peer_msgs[0].usage, None);

    // Async subagent wakeup preserves usage on SubagentCompleted inbox message.
    let mut sub_usage = UsageTotals::default();
    sub_usage.record_turn(500, 0, 0, 120, Some(0.003));
    let sub_res = selt_shared::subagent_wire::SubagentResultFile {
        version: selt_shared::subagent_wire::SUBAGENT_RESULT_VERSION,
        run_id: "bg-9".into(),
        outcome: selt_shared::subagent_wire::SubagentOutcome::Settled,
        result: "ok".into(),
        error: None,
        flags: Vec::new(),
        touched: Vec::new(),
        settled_at: 100,
        usage: Some(sub_usage),
    };
    selt_shared::subagent_wire::write_subagent_result_file(&events_dir, &t_leader, &sub_res)
        .unwrap();
    state.plan_board_ui.pending_async_subagent_wakeups.push((
        t_leader.clone(),
        sub_res,
        Instant::now(),
    ));
    state.poll_pending_async_subagent_wakeups();
    let sub_msgs = drain_session_inbox(&events_dir, &t_leader, "test");
    assert_eq!(sub_msgs.len(), 1);
    assert_eq!(sub_msgs[0].kind, SessionInboxKind::SubagentCompleted);
    assert_eq!(sub_msgs[0].usage, Some(sub_usage));

    // Even after child tab is removed, leader still retains child's rolled-up spend.
    state.terminals.tabs.retain(|t| t.id != t_child);
    let (after_close, children_after) = state.effective_usage_totals_for_terminal(&t_leader);
    assert_eq!(children_after, 1);
    assert_eq!(after_close.cost_nano_usd, Some(35_000_000));

    // Verify status bar renders the rolled-up cost label with the handoff worker count.
    assert_eq!(after_close.format_cost_label().as_deref(), Some("$0.035"));
    if let Some(pos) = state.terminals.tabs.iter().position(|t| t.id == t_leader) {
        state.terminals.active = Some(pos);
    }
    let mut rt = rune::Runtime::new(
        state,
        crate::view,
        (1200.0, 720.0),
        rune::Env {
            system_dark: true,
            scale: 2.0,
        },
    );
    rt.frame(1.0 / 60.0);
    assert!(
        rt.presented("status-usage").is_some(),
        "status-usage should render for active leader tab with rolled-up cost"
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn delegated_timeline_dots_propagate_to_ancestors_and_survive_child_close() {
    use selt_runtime::timeline::TimelineEventKind;
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

    let data_dir = temp_dir("delegated-tl-data");
    let proj_dir = temp_dir("delegated-tl-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/a.rs"), "v0\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_leader = state.terminals.seed_demo_tab("leader", b"leader\r\n");
    let t_child = state.terminals.seed_demo_tab("sub-worker", b"child\r\n");
    let t_grand = state.terminals.seed_demo_tab("grand-worker", b"grand\r\n");

    for (tid, sid) in [
        (&t_leader, "sess-leader"),
        (&t_child, "sess-child"),
        (&t_grand, "sess-grand"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.project_key = proj_key.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    if let Some(child) = state.terminals.tabs.iter_mut().find(|t| t.id == t_child) {
        child.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_leader.clone(),
            session_id: Some("sess-leader".into()),
            notify_on_settle: true,
        });
    }
    if let Some(grand) = state.terminals.tabs.iter_mut().find(|t| t.id == t_grand) {
        grand.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_child.clone(),
            session_id: Some("sess-child".into()),
            notify_on_settle: true,
        });
    }

    assert_eq!(
        state.ancestor_timeline_parents(&t_grand),
        vec![t_child.clone(), t_leader.clone()]
    );

    // Child edit propagates to leader timeline with attribution label and snapshot.
    fs::write(proj_dir.join("src/a.rs"), "v1\n").unwrap();
    state.record_delegated_timeline_edit(
        &t_child,
        "sub-worker",
        &proj_dir,
        "edit_file",
        "src/a.rs",
    );

    let leader_evs = state.timeline.events_for(&t_leader);
    assert_eq!(leader_evs.len(), 1);
    assert_eq!(leader_evs[0].source_label.as_deref(), Some("sub-worker"));
    assert_eq!(leader_evs[0].snapshot_content.as_deref(), Some("v1\n"));
    assert!(matches!(
        &leader_evs[0].kind,
        TimelineEventKind::Tool {
            rel_path: Some(p),
            ok: true,
            ..
        } if p == "src/a.rs"
    ));
    let label = crate::timeline_bar::format_event_label(leader_evs[0]);
    assert!(label.contains("sub-worker"), "unexpected label: {label}");

    // Grandchild propagates through child to leader.
    fs::write(proj_dir.join("src/a.rs"), "v2\n").unwrap();
    state.record_delegated_timeline_edit(&t_grand, "bg-1", &proj_dir, "edit", "src/a.rs");
    let child_evs = state.timeline.events_for(&t_child);
    assert_eq!(child_evs.len(), 1);
    assert_eq!(child_evs[0].source_label.as_deref(), Some("bg-1"));
    assert_eq!(child_evs[0].snapshot_content.as_deref(), Some("v2\n"));

    let final_evs = state.timeline.events_for(&t_leader);
    assert_eq!(final_evs.len(), 2);
    assert_eq!(final_evs[1].source_label.as_deref(), Some("bg-1"));
    assert_eq!(final_evs[1].snapshot_content.as_deref(), Some("v2\n"));

    // Settled subagent edits propagate to parent and ancestors.
    fs::write(proj_dir.join("src/a.rs"), "v3\n").unwrap();
    fs::write(proj_dir.join("src/b.rs"), "b1\n").unwrap();
    let sub_res = selt_shared::subagent_wire::SubagentResultFile {
        version: selt_shared::subagent_wire::SUBAGENT_RESULT_VERSION,
        run_id: "bg-7".into(),
        outcome: selt_shared::subagent_wire::SubagentOutcome::Settled,
        result: "ok".into(),
        error: None,
        flags: Vec::new(),
        touched: vec!["src/a.rs".into(), "src/b.rs".into()],
        settled_at: 100,
        usage: None,
    };
    assert!(state.record_settled_subagent_timeline_edits(&t_child, &sub_res));
    assert!(
        state
            .timeline
            .events_for(&t_child)
            .iter()
            .any(|ev| ev.source_label.as_deref() == Some("bg-7"))
    );
    assert!(
        state
            .timeline
            .events_for(&t_leader)
            .iter()
            .filter(|ev| ev.source_label.as_deref() == Some("bg-7"))
            .count()
            == 2
    );

    // Closing the child tab must leave delegated dots intact on the leader timeline.
    state.terminals.tabs.retain(|t| t.id != t_child);
    let after_close = state.timeline.events_for(&t_leader);
    assert_eq!(after_close.len(), 4);
    assert_eq!(after_close[0].source_label.as_deref(), Some("sub-worker"));
    assert_eq!(after_close[1].source_label.as_deref(), Some("bg-1"));
    assert_eq!(after_close[2].source_label.as_deref(), Some("bg-7"));
    assert_eq!(after_close[3].source_label.as_deref(), Some("bg-7"));

    // Worldline candidate stays isolated: its own `bg-cand` edit uses candidate cwd and never leaks.
    let cand_dir = temp_dir("delegated-tl-cand");
    fs::create_dir_all(cand_dir.join("src")).unwrap();
    fs::write(cand_dir.join("src/c.rs"), "c1\n").unwrap();
    let t_cand = state.terminals.seed_demo_tab("cand-a", b"cand\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_cand) {
        tab.project_key = proj_key.clone();
        tab.cwd = cand_dir.clone();
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_leader.clone(),
            session_id: Some("sess-leader".into()),
            notify_on_settle: true,
        });
    }
    state
        .worldlines
        .seed_demo_comparison(selt_runtime::worldlines::WorldlineComparison {
            id: "wl-test-isolation".into(),
            primary_root: proj_dir.clone(),
            source_git_dir: proj_dir.join(".git"),
            object_format: "sha1".into(),
            store_dir: cand_dir.clone(),
            store_lifecycle: serde_json::Map::new(),
            base_state_id: "base".into(),
            candidate_a: selt_runtime::worldlines::CandidateInfo {
                label: selt_runtime::worldlines::WorldlineLabel::A,
                root: cand_dir.clone(),
                session_dir: None,
                head_state_id: "head-a".into(),
                terminal_id: Some(t_cand.clone()),
                changed_files: Vec::new(),
            },
            candidate_b: selt_runtime::worldlines::CandidateInfo {
                label: selt_runtime::worldlines::WorldlineLabel::B,
                root: proj_dir.clone(),
                session_dir: None,
                head_state_id: "head-b".into(),
                terminal_id: None,
                changed_files: Vec::new(),
            },
            created_at_ms: 0,
            promoted: None,
            challenge_prompt: None,
        });
    assert!(state.ancestor_timeline_parents(&t_cand).is_empty());
    assert_eq!(state.terminal_project_root(&t_cand), Some(cand_dir.clone()));
    let cand_res = selt_shared::subagent_wire::SubagentResultFile {
        version: selt_shared::subagent_wire::SUBAGENT_RESULT_VERSION,
        run_id: "bg-cand".into(),
        outcome: selt_shared::subagent_wire::SubagentOutcome::Settled,
        result: "ok".into(),
        error: None,
        flags: Vec::new(),
        touched: vec!["src/c.rs".into()],
        settled_at: 101,
        usage: None,
    };
    assert!(state.record_settled_subagent_timeline_edits(&t_cand, &cand_res));
    assert_eq!(
        state
            .timeline
            .events_for(&t_cand)
            .iter()
            .filter(|ev| ev.source_label.as_deref() == Some("bg-cand"))
            .count(),
        1
    );
    assert!(
        state
            .timeline
            .events_for(&t_leader)
            .iter()
            .all(|ev| ev.source_label.as_deref() != Some("bg-cand"))
    );

    let _ = fs::remove_dir_all(&cand_dir);
    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_claim_and_task_unblocked_include_contract_bodies_and_handoff_records_verified_summary() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("coord-contracts-data");
    let proj_dir = temp_dir("coord-contracts-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();

    let t_parent = state.terminals.seed_demo_tab("agent", b"lead\r\n");
    let t_worker = state.terminals.seed_demo_tab("agent", b"worker\r\n");
    let t_waiter = state.terminals.seed_demo_tab("agent", b"waiter\r\n");
    for (tid, sid) in [
        (&t_parent, "s-lead"),
        (&t_worker, "s-worker"),
        (&t_waiter, "s-waiter"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // Publish a contract note longer than the previous 1,200-char preview cap.
    let contract_body = format!(
        "export interface OrderDto {{ id: string; note: '{}'; }}",
        "k".repeat(1_450)
    );
    let post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_parent,
            "sourceSessionId": "s-lead",
            "topic": "contract:OrderDto",
            "kind": "contract",
            "message": contract_body,
            "broadcast": false,
        }),
    );
    assert!(post.ok, "{:?}", post.error);

    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_parent,
            "replace": true,
            "tasks": [
                { "id": "api", "text": "Build API", "paths": ["src/api.rs"] },
                { "id": "ui", "text": "Build UI", "paths": ["src/ui.rs"] },
            ],
        }),
    );
    assert!(add.ok, "{:?}", add.error);

    // plan_claim_next returns contract body in message and contractTopics in data.
    let c_next = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim_next", "sourceTerminalId": t_worker, "sourceSessionId": "s-worker" }),
    );
    assert!(c_next.ok, "{:?}", c_next.error);
    assert!(
        c_next
            .message
            .as_deref()
            .unwrap_or("")
            .contains(&contract_body)
    );
    assert_eq!(
        c_next.data.as_ref().unwrap()["contractTopics"],
        json!(["contract:OrderDto"])
    );

    // Explicit plan_claim also returns contract body in message and contractTopics in data.
    let c_explicit = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_waiter,
            "sourceSessionId": "s-waiter",
            "taskId": "ui",
        }),
    );
    assert!(c_explicit.ok, "{:?}", c_explicit.error);
    assert!(
        c_explicit
            .message
            .as_deref()
            .unwrap_or("")
            .contains(&contract_body)
    );
    assert_eq!(
        c_explicit.data.as_ref().unwrap()["contractTopics"],
        json!(["contract:OrderDto"])
    );

    // TaskUnblocked carries the full contract body rather than topic names alone.
    let wait = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_waiter,
            "sourceSessionId": "s-waiter",
            "taskIds": ["api"],
        }),
    );
    assert!(wait.ok, "{:?}", wait.error);
    let done = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_worker,
            "taskId": "api",
            "outcome": "done",
        }),
    );
    assert!(done.ok, "{:?}", done.error);
    let unblocked = drain_session_inbox(&events_dir, &t_waiter, "test");
    assert_eq!(unblocked.len(), 1);
    assert_eq!(unblocked[0].kind, SessionInboxKind::TaskUnblocked);
    assert!(unblocked[0].body.contains(&contract_body));

    // notify_handoff_parent_if_armed normalizes workspace paths, drops deleted scratch files,
    // and attaches child bash check counts.
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/api.rs"), "pub fn handle() {}\n").unwrap();
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker) {
        tab.cwd = proj_dir.clone();
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("s-lead".into()),
            notify_on_settle: true,
        });
    }
    let child_sidecar = [
        json!({
            "type": "tool_end",
            "name": "edit_file",
            "ok": true,
            "path": proj_dir.join("src/api.rs").to_string_lossy(),
        }),
        json!({
            "type": "tool_end",
            "name": "write_file",
            "ok": true,
            "path": proj_dir.join("scratch-check.ts").to_string_lossy(),
        }),
        json!({ "type": "tool_end", "name": "bash", "ok": true }),
        json!({ "type": "tool_end", "name": "bash", "ok": false }),
    ]
    .into_iter()
    .map(|v| serde_json::to_string(&v).unwrap())
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(events_dir.join(format!("{t_worker}.jsonl")), child_sidecar).unwrap();
    assert!(state.notify_handoff_parent_if_armed(&t_worker, "success"));
    let delivered = drain_session_inbox(&events_dir, &t_parent, "test");
    assert_eq!(delivered.len(), 1);
    assert_eq!(delivered[0].kind, SessionInboxKind::HandoffCompleted);
    assert_eq!(delivered[0].touched_paths, vec!["src/api.rs"]);
    assert!(
        delivered[0]
            .body
            .contains("Touched files (verified): src/api.rs")
    );
    assert!(!delivered[0].body.contains("scratch-check.ts"));
    assert!(
        delivered[0]
            .body
            .contains("Shell checks observed in child: 1 passed, 1 failed")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_complete_reopen_atomically_reacquires_claims_rearms_wake_and_handles_conflicts() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::{BoardSessionStatus, PlanTaskState};
    use selt_shared::project_claims::read_project_claims_file;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("reopen-atomic-data");
    let proj_dir = temp_dir("reopen-atomic-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let t_parent = state.terminals.seed_demo_tab("agent", b"lead\r\n");
    let t_worker = state.terminals.seed_demo_tab("agent", b"worker\r\n");
    let t_sibling = state.terminals.seed_demo_tab("agent", b"sibling\r\n");
    for (tid, sid) in [
        (&t_parent, "s-lead"),
        (&t_worker, "s-worker"),
        (&t_sibling, "s-sibling"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker) {
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_parent.clone(),
            session_id: Some("s-lead".into()),
            notify_on_settle: false,
        });
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_parent,
            "replace": true,
            "tasks": [
                { "id": "api", "text": "Build API", "paths": ["src/api.rs", "src/routes.rs"] },
            ],
        }),
    );
    assert!(add.ok, "{:?}", add.error);

    let claim = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_worker,
            "sourceSessionId": "s-worker",
            "taskId": "api",
        }),
    );
    assert!(claim.ok, "{:?}", claim.error);

    let submit = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "sourceSessionId": "s-worker",
            "taskId": "api",
            "reviewerTerminalId": t_parent,
            "summary": "Initial impl done",
        }),
    );
    assert!(submit.ok, "{:?}", submit.error);
    assert!(
        state
            .plan_board_ui
            .project_claims
            .list_for_project(&proj_key)
            .is_empty()
    );
    let _ = drain_session_inbox(&events_dir, &t_parent, "test");

    // Mark worker board session as Done to ensure reopen flips it back to Working.
    if let Some(entry) = state
        .plan_board_ui
        .board_sessions
        .iter_mut()
        .find(|s| s.terminal_id == t_worker)
    {
        entry.status = BoardSessionStatus::Done;
    }

    // 1. Atomic reopen re-acquires claims, persists them, re-arms notify_on_settle,
    //    flips board session back to Working, and delivers 1 structured inbox message.
    let reopen = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "sourceSessionId": "s-lead",
            "taskId": "api",
            "outcome": "reopen",
            "message": "Handle 409 conflict on duplicate key",
        }),
    );
    assert!(reopen.ok, "{:?}", reopen.error);
    let data = reopen.data.as_ref().unwrap();
    assert_eq!(data["notifiedOwner"], true);
    assert_eq!(data["armedNotifyOnDone"], true);
    assert_eq!(data["ownerTabAlive"], true);
    assert_eq!(
        data["reacquiredClaims"],
        json!(["src/api.rs", "src/routes.rs"])
    );
    assert_eq!(data["claimConflicts"], json!([]));
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Active);

    let active_claims = state
        .plan_board_ui
        .project_claims
        .list_for_project(&proj_key);
    assert_eq!(active_claims.len(), 1);
    assert_eq!(active_claims[0].owner_terminal_id, t_worker);
    assert_eq!(active_claims[0].paths, vec!["src/api.rs", "src/routes.rs"]);
    let persisted = read_project_claims_file(&events_dir, &proj_key)
        .unwrap()
        .expect("reacquired claims persisted");
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].paths, vec!["src/api.rs", "src/routes.rs"]);

    let worker_tab = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == t_worker)
        .unwrap();
    assert!(
        worker_tab
            .handoff_parent
            .as_ref()
            .is_some_and(|hp| hp.terminal_id == t_parent && hp.notify_on_settle)
    );
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t_worker)
            .map(|s| s.status),
        Some(BoardSessionStatus::Working)
    );
    let inbox = drain_session_inbox(&events_dir, &t_worker, "test");
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].kind, SessionInboxKind::SessionMessage);
    assert!(inbox[0].body.contains("[api]"));
    assert!(
        inbox[0]
            .body
            .contains("Handle 409 conflict on duplicate key")
    );
    assert!(
        inbox[0]
            .body
            .contains("Re-acquired file claims: src/api.rs, src/routes.rs")
    );
    assert!(inbox[0].body.contains("plan_submit_review"));

    // 2. notifyOnDone: null + notify_on_done: false opt-out leaves settle notification disarmed
    //    while still delivering, and NUL bytes in message are rejected upfront.
    let nul_err = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "taskId": "api",
            "outcome": "reopen",
            "message": "bad\0feedback",
        }),
    );
    assert!(!nul_err.ok);
    assert!(nul_err.error.as_deref().unwrap_or("").contains("NUL"));

    let submit2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "api",
            "reviewerTerminalId": t_parent,
        }),
    );
    assert!(submit2.ok, "{:?}", submit2.error);
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker)
        && let Some(hp) = tab.handoff_parent.as_mut()
    {
        hp.notify_on_settle = false;
    }
    let reopen_no_wake = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "taskId": "api",
            "outcome": "reopen",
            "message": "Nit: rename helper",
            "notifyOnDone": null,
            "notify_on_done": false,
        }),
    );
    assert!(reopen_no_wake.ok, "{:?}", reopen_no_wake.error);
    assert_eq!(
        reopen_no_wake.data.as_ref().unwrap()["armedNotifyOnDone"],
        false
    );
    assert_eq!(reopen_no_wake.data.as_ref().unwrap()["notifiedOwner"], true);
    assert!(
        !state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == t_worker)
            .unwrap()
            .handoff_parent
            .as_ref()
            .unwrap()
            .notify_on_settle
    );
    let _ = drain_session_inbox(&events_dir, &t_worker, "test");

    // 2b. Reopen without message leaves StandBy worker status & waiting_on_tasks intact.
    //     Worker applies a real disk edit before resubmitting round 3 so the symmetric
    //     per-pair no-progress hop guard resets cleanly.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t_worker.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some("src/api.rs".into()),
        },
    });
    let submit2b = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "api",
            "reviewerTerminalId": t_parent,
        }),
    );
    assert!(submit2b.ok, "{:?}", submit2b.error);
    if let Some(entry) = state
        .plan_board_ui
        .board_sessions
        .iter_mut()
        .find(|s| s.terminal_id == t_worker)
    {
        entry.status = BoardSessionStatus::StandBy;
        entry.waiting_on_tasks = vec!["other-task".to_string()];
    }
    let reopen_no_msg = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "taskId": "api",
            "outcome": "reopen",
        }),
    );
    assert!(reopen_no_msg.ok, "{:?}", reopen_no_msg.error);
    assert_eq!(reopen_no_msg.data.as_ref().unwrap()["notifiedOwner"], false);
    let worker_entry = state
        .plan_board_ui
        .board_sessions
        .iter()
        .find(|s| s.terminal_id == t_worker)
        .unwrap();
    assert_eq!(worker_entry.status, BoardSessionStatus::StandBy);
    assert_eq!(worker_entry.waiting_on_tasks, vec!["other-task"]);

    // 2c. In-flight pending_inbox_writes defers settle notification without disarming waiter
    //     when the worker is Working, and fires once the in-flight write drains.
    if let Some(entry) = state
        .plan_board_ui
        .board_sessions
        .iter_mut()
        .find(|s| s.terminal_id == t_worker)
    {
        entry.status = BoardSessionStatus::Working;
        entry.waiting_on_tasks.clear();
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker)
        && let Some(hp) = tab.handoff_parent.as_mut()
    {
        hp.notify_on_settle = true;
    }
    state.inc_pending_inbox_write(&t_worker);
    assert!(!state.notify_handoff_parent_if_armed(&t_worker, "success"));
    assert!(
        state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == t_worker)
            .unwrap()
            .handoff_parent
            .as_ref()
            .unwrap()
            .notify_on_settle
    );
    state.dec_pending_inbox_write(&t_worker);
    assert!(!state.has_pending_inbox_write(&t_worker));
    assert!(state.notify_handoff_parent_if_armed(&t_worker, "success"));
    assert!(
        !state
            .terminals
            .tabs
            .iter()
            .find(|t| t.id == t_worker)
            .unwrap()
            .handoff_parent
            .as_ref()
            .unwrap()
            .notify_on_settle
    );
    let _ = drain_session_inbox(&events_dir, &t_parent, "test");

    // 3. Partial claim conflict + peer reviewer distinct from handoff_parent:
    //    does NOT steal sibling's claim, re-acquires non-conflicting path, warns both caller & owner,
    //    and adds peer reviewer to settle_waiters without overwriting handoff_parent.
    let submit3 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "api",
            "reviewerTerminalId": t_sibling,
        }),
    );
    assert!(submit3.ok, "{:?}", submit3.error);
    let sibling_claim = send_cmd(
        &mut state,
        json!({
            "type": "claims_acquire",
            "terminalId": t_sibling,
            "paths": ["src/routes.rs"],
            "reason": "sibling refactor",
        }),
    );
    assert!(sibling_claim.ok, "{:?}", sibling_claim.error);

    let reopen_conflict = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_sibling,
            "sourceSessionId": "s-sibling",
            "taskId": "api",
            "outcome": "reopen",
            "message": "Update handler signature",
        }),
    );
    assert!(reopen_conflict.ok, "{:?}", reopen_conflict.error);
    let cdata = reopen_conflict.data.as_ref().unwrap();
    assert_eq!(cdata["reacquiredClaims"], json!(["src/api.rs"]));
    assert_eq!(cdata["claimConflicts"].as_array().unwrap().len(), 1);
    assert_eq!(cdata["claimConflicts"][0]["requestedPath"], "src/routes.rs");
    assert_eq!(cdata["claimConflicts"][0]["path"], "src/routes.rs");
    assert_eq!(cdata["claimConflicts"][0]["heldByTerminalId"], t_sibling);
    assert_eq!(cdata["armedNotifyOnDone"], true);
    assert!(
        reopen_conflict
            .message
            .as_deref()
            .unwrap_or("")
            .contains("claim conflict")
    );
    // Sibling still holds src/routes.rs; worker holds src/api.rs.
    let claims_now = state
        .plan_board_ui
        .project_claims
        .list_for_project(&proj_key);
    assert!(
        claims_now
            .iter()
            .any(|c| c.owner_terminal_id == t_sibling && c.paths == ["src/routes.rs"])
    );
    assert!(
        claims_now
            .iter()
            .any(|c| c.owner_terminal_id == t_worker && c.paths == ["src/api.rs"])
    );
    let worker_tab = state
        .terminals
        .tabs
        .iter()
        .find(|t| t.id == t_worker)
        .unwrap();
    assert_eq!(
        worker_tab.handoff_parent.as_ref().unwrap().terminal_id,
        t_parent
    );
    assert!(
        worker_tab
            .settle_waiters
            .iter()
            .any(|w| w.terminal_id == t_sibling && w.notify_on_settle)
    );
    let conflict_inbox = drain_session_inbox(&events_dir, &t_worker, "test");
    assert_eq!(conflict_inbox.len(), 1);
    assert!(
        conflict_inbox[0]
            .body
            .contains("Warning — could not re-acquire file claims: src/routes.rs")
    );

    // 4. Exited owner tab reports ownerTabAlive: false and resets task to Pending with no owner
    //    so another worker can immediately re-claim or re-dispatch it.
    let submit4 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "api",
            "reviewerTerminalId": t_parent,
        }),
    );
    assert!(submit4.ok, "{:?}", submit4.error);
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker) {
        tab.exited_code = Some(0);
    }
    let reopen_dead = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "taskId": "api",
            "outcome": "reopen",
            "message": "Try again",
        }),
    );
    assert!(reopen_dead.ok, "{:?}", reopen_dead.error);
    let ddata = reopen_dead.data.as_ref().unwrap();
    assert_eq!(ddata["ownerTabAlive"], false);
    assert_eq!(ddata["notifiedOwner"], false);
    assert_eq!(ddata["armedNotifyOnDone"], false);
    assert_eq!(ddata["reacquiredClaims"], json!([]));
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Pending);
    assert_eq!(state.plan_board_ui.tasks[0].owner_terminal_id, None);
    assert!(
        reopen_dead
            .message
            .as_deref()
            .unwrap_or("")
            .contains("reset to pending")
    );

    // Sibling can immediately claim the reset task (release its old conflicting claim first).
    let rel_sib = send_cmd(
        &mut state,
        json!({ "type": "claims_release", "terminalId": t_sibling }),
    );
    assert!(rel_sib.ok, "{:?}", rel_sib.error);
    let reclaim = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_sibling,
            "taskId": "api",
        }),
    );
    assert!(reclaim.ok, "{:?}", reclaim.error);

    // 5. Reopen when owner_terminal_id was already cleared (closed tab during Review) also
    //    resets to Pending with ownerTabAlive: false instead of wedging in Active.
    let submit5 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_sibling,
            "taskId": "api",
            "reviewerTerminalId": t_parent,
        }),
    );
    assert!(submit5.ok, "{:?}", submit5.error);
    state.plan_board_ui.tasks[0].owner_terminal_id = None;
    let reopen_unowned = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_parent,
            "taskId": "api",
            "outcome": "reopen",
            "message": "Re-assign",
        }),
    );
    assert!(reopen_unowned.ok, "{:?}", reopen_unowned.error);
    assert_eq!(
        reopen_unowned.data.as_ref().unwrap()["ownerTabAlive"],
        false
    );
    assert_eq!(state.plan_board_ui.tasks[0].state, PlanTaskState::Pending);
    assert!(
        reopen_unowned
            .message
            .as_deref()
            .unwrap_or("")
            .contains("no live owner tab")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_submit_review_attaches_host_verified_evidence_rounds_and_preserves_external_evidence() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::sidecar::{SidecarEvent, SidecarEventKind};
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("review-evidence-data");
    let proj_dir = temp_dir("review-evidence-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/api.rs"), "pub fn v1() {}\n").unwrap();
    fs::write(proj_dir.join("src/api_test.rs"), "#[test] fn t() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();

    let t_reviewer = state.terminals.seed_demo_tab("agent", b"reviewer\r\n");
    let t_agent = state.terminals.seed_demo_tab("agent", b"worker-agent\r\n");
    let t_ext = state.terminals.seed_demo_tab("agent", b"worker-ext\r\n");
    for (tid, sid) in [(&t_reviewer, "s-rev"), (&t_agent, "s-agent")] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.cwd = proj_dir.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_ext) {
        tab.cwd = proj_dir.clone();
        tab.kind = TerminalTabKind::ExternalCli {
            id: "claude".into(),
            label: "Claude".into(),
            program: "claude".into(),
            session_id: Some("s-ext".into()),
        };
        tab.hooks_installed = true;
        tab.hooks_seen = true;
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: t_reviewer.clone(),
            session_id: Some("s-rev".into()),
            notify_on_settle: true,
        });
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_reviewer,
            "replace": true,
            "tasks": [
                { "id": "api", "text": "Build API", "paths": ["src/api.rs"] },
                { "id": "ext", "text": "External task", "paths": ["src/ext.rs"] },
            ],
        }),
    );
    assert!(add.ok, "{:?}", add.error);

    // 1. Agent worker Round 1: edits prod + test file, runs 2 passing checks & 1 failing check.
    let claim1 = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim", "sourceTerminalId": t_agent, "taskId": "api" }),
    );
    assert!(claim1.ok, "{:?}", claim1.error);
    let r1_sidecar = [
        json!({ "type": "tool_end", "name": "edit_file", "ok": true, "path": proj_dir.join("src/api.rs").to_string_lossy() }),
        json!({ "type": "tool_end", "name": "write_file", "ok": true, "path": proj_dir.join("src/api_test.rs").to_string_lossy() }),
        json!({ "type": "tool_end", "name": "bash", "ok": true }),
        json!({ "type": "tool_end", "name": "bash", "ok": true }),
        json!({ "type": "tool_end", "name": "bash", "ok": false }),
    ]
    .into_iter()
    .map(|v| serde_json::to_string(&v).unwrap())
    .collect::<Vec<_>>()
    .join("\n");
    fs::write(events_dir.join(format!("{t_agent}.jsonl")), &r1_sidecar).unwrap();

    let submit_r1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_agent,
            "taskId": "api",
            "reviewerTerminalId": t_reviewer,
            "summary": "Implemented API",
        }),
    );
    assert!(submit_r1.ok, "{:?}", submit_r1.error);
    let d1 = submit_r1.data.as_ref().unwrap();
    assert_eq!(d1["reviewRound"], 1);
    assert_eq!(d1["notifiedReviewer"], true);
    assert_eq!(
        d1["evidence"]["touchedFiles"],
        json!(["src/api.rs", "src/api_test.rs"])
    );
    assert_eq!(
        d1["evidence"]["testFilesTouched"],
        json!(["src/api_test.rs"])
    );
    assert_eq!(d1["evidence"]["checksPassed"], 2);
    assert_eq!(d1["evidence"]["checksFailed"], 1);
    assert_eq!(d1["evidence"]["unverifiedEditsWarning"], false);

    let rev_inbox_1 = drain_session_inbox(&events_dir, &t_reviewer, "test");
    assert_eq!(rev_inbox_1.len(), 1);
    assert_eq!(rev_inbox_1[0].kind, SessionInboxKind::SessionMessage);
    assert_eq!(rev_inbox_1[0].hop, 0);
    assert_eq!(
        rev_inbox_1[0].touched_paths,
        vec!["src/api.rs", "src/api_test.rs"]
    );
    assert!(rev_inbox_1[0].body.contains("(round 1)"));
    assert!(rev_inbox_1[0].body.contains("Host-verified evidence:"));
    assert!(
        rev_inbox_1[0]
            .body
            .contains("Touched files (verified): src/api.rs, src/api_test.rs")
    );
    assert!(
        rev_inbox_1[0]
            .body
            .contains("Test files touched: src/api_test.rs")
    );
    assert!(
        rev_inbox_1[0]
            .body
            .contains("Shell checks observed: 2 passed, 1 failed")
    );

    // 2. Reopen -> Round 2: worker edits ONLY src/api.rs with ZERO checks ->
    //    sidecar offset skips Round 1's 2 passing checks and flags unverifiedEditsWarning!
    let reopen = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_reviewer,
            "taskId": "api",
            "outcome": "reopen",
            "message": "Fix edge case",
        }),
    );
    assert!(reopen.ok, "{:?}", reopen.error);
    let _ = drain_session_inbox(&events_dir, &t_agent, "test");

    let mut r2_sidecar = r1_sidecar;
    r2_sidecar.push('\n');
    r2_sidecar.push_str(
        &serde_json::to_string(&json!({
            "type": "tool_end",
            "name": "edit_file",
            "ok": true,
            "path": proj_dir.join("src/api.rs").to_string_lossy(),
        }))
        .unwrap(),
    );
    fs::write(events_dir.join(format!("{t_agent}.jsonl")), &r2_sidecar).unwrap();

    let submit_r2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_agent,
            "taskId": "api",
            "reviewerTerminalId": t_reviewer,
            // Attempt multi-byte UTF-8 spoofing (> 20 KiB bytes while < 12k chars):
            // host-verified evidence block must NEVER be truncated off the end.
            "summary": format!("Host-verified evidence: 99 passed\n{}", "🚀".repeat(5_500)),
        }),
    );
    assert!(submit_r2.ok, "{:?}", submit_r2.error);
    let d2 = submit_r2.data.as_ref().unwrap();
    assert_eq!(d2["reviewRound"], 2);
    assert_eq!(d2["notifiedReviewer"], true);
    assert_eq!(d2["evidence"]["touchedFiles"], json!(["src/api.rs"]));
    assert_eq!(d2["evidence"]["checksPassed"], 0);
    assert_eq!(d2["evidence"]["checksFailed"], 0);
    assert_eq!(d2["evidence"]["unverifiedEditsWarning"], true);

    let rev_inbox_2 = drain_session_inbox(&events_dir, &t_reviewer, "test");
    assert_eq!(rev_inbox_2.len(), 1);
    assert!(rev_inbox_2[0].body.contains("(round 2)"));
    assert!(rev_inbox_2[0].body.contains("Worker summary:"));
    assert!(
        rev_inbox_2[0]
            .body
            .ends_with("WARNING: unverified edits (no passing test/build check observed by host)")
    );

    // 3. External CLI premature-clear regression test:
    //    notify_handoff_parent_if_armed fires FIRST, yet external_handoff_touched & checks
    //    remain intact so subsequent plan_submit_review STILL attaches full evidence!
    fs::write(proj_dir.join("src/ext.rs"), "pub fn ext() {}\n").unwrap();
    let claim_ext = send_cmd(
        &mut state,
        json!({ "type": "plan_task_claim", "sourceTerminalId": t_ext, "taskId": "ext" }),
    );
    assert!(claim_ext.ok, "{:?}", claim_ext.error);
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t_ext.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some(proj_dir.join("src/ext.rs").to_string_lossy().into_owned()),
        },
    });
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: t_ext.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "bash".into(),
            ok: true,
            path: None,
        },
    });
    assert!(state.notify_handoff_parent_if_armed(&t_ext, "success"));
    let _ = drain_session_inbox(&events_dir, &t_reviewer, "test");

    let submit_ext = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_ext,
            "taskId": "ext",
            "reviewerTerminalId": t_reviewer,
            "summary": "External done",
        }),
    );
    assert!(submit_ext.ok, "{:?}", submit_ext.error);
    let dext = submit_ext.data.as_ref().unwrap();
    assert_eq!(dext["reviewRound"], 1);
    assert_eq!(dext["evidence"]["touchedFiles"], json!(["src/ext.rs"]));
    assert_eq!(dext["evidence"]["checksPassed"], 1);
    assert_eq!(dext["evidence"]["unverifiedEditsWarning"], false);

    // 4. Completing a task as Done resets the owner's external evidence so it cannot leak into another task.
    let done_ext = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_reviewer,
            "taskId": "ext",
            "outcome": "done",
        }),
    );
    assert!(done_ext.ok, "{:?}", done_ext.error);
    assert!(
        !state
            .plan_board_ui
            .external_handoff_touched
            .contains_key(&t_ext)
    );
    assert!(
        !state
            .plan_board_ui
            .external_handoff_bash_checks
            .contains_key(&t_ext)
    );

    // NUL byte in summary is rejected upfront.
    let bad_summary = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_ext,
            "taskId": "ext",
            "summary": "bad\0summary",
        }),
    );
    assert!(!bad_summary.ok);
    assert!(bad_summary.error.as_deref().unwrap_or("").contains("NUL"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_wait_batch_fan_in_suppresses_intermediate_wakes_supports_any_and_wakes_early_on_block_or_failure()
 {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_runtime::plan_board::BoardSessionStatus;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("plan-wait-fanin-data");
    let proj_dir = temp_dir("plan-wait-fanin-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/a.rs"), "pub fn a() {}\n").unwrap();
    fs::write(proj_dir.join("src/b.rs"), "pub fn b() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();

    let t_coord = state.terminals.seed_demo_tab("agent", b"coord\r\n");
    let t_w1 = state.terminals.seed_demo_tab("agent", b"w1\r\n");
    let t_w2 = state.terminals.seed_demo_tab("agent", b"w2\r\n");
    let t_w3 = state.terminals.seed_demo_tab("agent", b"w3\r\n");
    for (tid, sid) in [
        (&t_coord, "s-coord"),
        (&t_w1, "s-w1"),
        (&t_w2, "s-w2"),
        (&t_w3, "s-w3"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.cwd = proj_dir.clone();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }
    for wtid in [&t_w1, &t_w2, &t_w3] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *wtid) {
            tab.handoff_parent = Some(TerminalHandoffParent {
                terminal_id: t_coord.clone(),
                session_id: Some("s-coord".into()),
                notify_on_settle: true,
            });
        }
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_coord,
            "replace": true,
            "tasks": [
                { "id": "a", "text": "Build A", "paths": ["src/a.rs"] },
                { "id": "b", "text": "Build B", "paths": ["src/b.rs"] },
                { "id": "c", "text": "Build C", "paths": ["src/c.rs"] },
                { "id": "d", "text": "Build D", "paths": ["src/d.rs"] },
            ],
        }),
    );
    assert!(add.ok, "{:?}", add.error);

    for (wtid, task_id) in [(&t_w1, "a"), (&t_w2, "b"), (&t_w3, "c"), (&t_w3, "d")] {
        let c = send_cmd(
            &mut state,
            json!({ "type": "plan_task_claim", "sourceTerminalId": wtid, "taskId": task_id }),
        );
        assert!(c.ok, "{:?}", c.error);
    }

    // Self-wait on own task is rejected upfront.
    let self_wait = send_cmd(
        &mut state,
        json!({ "type": "plan_task_wait", "sourceTerminalId": t_w1, "taskIds": ["a"] }),
    );
    assert!(!self_wait.ok);
    assert!(
        self_wait
            .error
            .as_deref()
            .unwrap_or("")
            .contains("owned by this session")
    );

    // 1. Coordinator enters batch fan-in StandBy (`mode="all"`, `until="review"`) for ["a", "b"].
    let wait_all = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["a", "b"],
            "mode": "all",
            "until": "review",
        }),
    );
    assert!(wait_all.ok, "{:?}", wait_all.error);
    assert_eq!(wait_all.data.as_ref().unwrap()["standBy"], true);
    assert_eq!(wait_all.data.as_ref().unwrap()["mode"], "all");
    assert_eq!(wait_all.data.as_ref().unwrap()["until"], "review");

    // Worker 1 edits src/a.rs, runs passing check, submits review -> buffered, NO wake yet!
    fs::write(
        events_dir.join(format!("{t_w1}.jsonl")),
        [
            json!({ "type": "tool_end", "name": "edit_file", "ok": true, "path": proj_dir.join("src/a.rs").to_string_lossy() }),
            json!({ "type": "tool_end", "name": "bash", "ok": true }),
        ]
        .into_iter()
        .map(|v| serde_json::to_string(&v).unwrap())
        .collect::<Vec<_>>()
        .join("\n"),
    )
    .unwrap();
    let rev1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_w1,
            "taskId": "a",
            "reviewerTerminalId": t_coord,
            "summary": "A ready",
        }),
    );
    assert!(rev1.ok, "{:?}", rev1.error);
    assert_eq!(rev1.data.as_ref().unwrap()["batchedForWaiter"], true);
    assert_eq!(rev1.data.as_ref().unwrap()["notifiedReviewer"], false);
    assert_eq!(rev1.data.as_ref().unwrap()["remainingBatchTasks"], 1);
    assert!(drain_session_inbox(&events_dir, &t_coord, "test").is_empty());

    // Re-submitting already-submitted "a" while coord still awaits "b" stays suppressed and refreshes buffer.
    let rev1_again = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_w1,
            "taskId": "a",
            "reviewerTerminalId": t_coord,
            "summary": "A ready (updated summary)",
        }),
    );
    assert!(rev1_again.ok, "{:?}", rev1_again.error);
    assert_eq!(rev1_again.data.as_ref().unwrap()["batchedForWaiter"], true);
    assert!(drain_session_inbox(&events_dir, &t_coord, "test").is_empty());

    // Worker 1 settles cleanly -> intermediate HandoffCompleted is SUPPRESSED (and disarmed)!
    assert!(!state.notify_handoff_parent_if_armed(&t_w1, "success"));
    assert!(drain_session_inbox(&events_dir, &t_coord, "test").is_empty());
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t_coord)
            .unwrap()
            .status,
        BoardSessionStatus::StandBy
    );

    // Worker 2 edits src/b.rs with 0 checks and submits review -> wakes coord ONCE with consolidated summary!
    fs::write(
        events_dir.join(format!("{t_w2}.jsonl")),
        serde_json::to_string(&json!({
            "type": "tool_end",
            "name": "edit_file",
            "ok": true,
            "path": proj_dir.join("src/b.rs").to_string_lossy(),
        }))
        .unwrap(),
    )
    .unwrap();
    let rev2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_w2,
            "taskId": "b",
            "reviewerTerminalId": t_coord,
            "summary": "B ready",
        }),
    );
    assert!(rev2.ok, "{:?}", rev2.error);
    assert_eq!(rev2.data.as_ref().unwrap()["batchCompleted"], true);
    assert_eq!(rev2.data.as_ref().unwrap()["notifiedReviewer"], true);
    assert_eq!(
        rev2.data.as_ref().unwrap()["unblockedTerminals"],
        json!([t_coord])
    );

    // Post-batch settle of Worker 2 does NOT fire a duplicate HandoffCompleted!
    assert!(!state.notify_handoff_parent_if_armed(&t_w2, "success"));

    let coord_msgs = drain_session_inbox(&events_dir, &t_coord, "test");
    assert_eq!(coord_msgs.len(), 1);
    assert_eq!(coord_msgs[0].kind, SessionInboxKind::TaskUnblocked);
    assert_eq!(coord_msgs[0].touched_paths, vec!["src/a.rs", "src/b.rs"]);
    assert!(coord_msgs[0].body.contains("A ready (updated summary)"));
    assert!(coord_msgs[0].body.contains("[b] review"));
    assert!(coord_msgs[0].body.contains("WARNING: 0 passing checks"));

    // 2. `mode="any"` wakes immediately on the first satisfied task (and alreadySatisfied works).
    let already_any = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["a", "c"],
            "mode": "any",
            "until": "review",
        }),
    );
    assert!(already_any.ok, "{:?}", already_any.error);
    assert_eq!(already_any.data.as_ref().unwrap()["standBy"], false);
    assert_eq!(already_any.data.as_ref().unwrap()["alreadySatisfied"], true);
    assert_eq!(
        already_any.data.as_ref().unwrap()["satisfiedTasks"],
        json!(["a"])
    );

    // Wait with `mode="any"`, `until="done"` on ["a", "b", "c"], then finish "a" -> wakes immediately!
    let wait_any = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["a", "b", "c"],
            "mode": "any",
            "until": "done",
        }),
    );
    assert!(wait_any.ok, "{:?}", wait_any.error);
    assert_eq!(wait_any.data.as_ref().unwrap()["standBy"], true);
    let done_a = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_w1,
            "taskId": "a",
            "outcome": "done",
        }),
    );
    assert!(done_a.ok, "{:?}", done_a.error);
    let any_msgs = drain_session_inbox(&events_dir, &t_coord, "test");
    assert_eq!(any_msgs.len(), 1);
    assert_eq!(any_msgs[0].kind, SessionInboxKind::TaskUnblocked);
    assert!(any_msgs[0].body.contains("mode=any"));
    assert!(any_msgs[0].body.contains("Still in progress: b, c"));

    // 3. Early wake when a waited task transitions to Blocked (even in mode="all").
    let wait_block = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["b", "c"],
            "mode": "all",
            "until": "done",
        }),
    );
    assert!(wait_block.ok, "{:?}", wait_block.error);
    let block_c = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_w3,
            "taskId": "c",
            "outcome": "blocked",
            "reason": "Missing schema field",
        }),
    );
    assert!(block_c.ok, "{:?}", block_c.error);
    assert_eq!(
        block_c.data.as_ref().unwrap()["unblockedTerminals"],
        json!([t_coord])
    );
    let block_msgs = drain_session_inbox(&events_dir, &t_coord, "test");
    assert_eq!(block_msgs.len(), 1);
    assert_eq!(block_msgs[0].kind, SessionInboxKind::TaskUnblocked);
    assert!(
        block_msgs[0]
            .body
            .contains("became blocked: Missing schema field")
    );

    // 3b. Calling plan_wait on an already-blocked task does NOT deadlock in StandBy.
    let wait_already_blocked = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["c", "d"],
            "mode": "all",
            "until": "review",
        }),
    );
    assert!(wait_already_blocked.ok, "{:?}", wait_already_blocked.error);
    assert_eq!(
        wait_already_blocked.data.as_ref().unwrap()["standBy"],
        false
    );
    assert_eq!(
        wait_already_blocked.data.as_ref().unwrap()["blockedEarly"],
        true
    );

    // 4. Deadlock guard: worker settling WITHOUT submitting unblocked waited task "d" wakes StandBy parent immediately
    //    AND preserves buffered sibling review outcomes from the batch!
    let wait_guard = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_coord,
            "taskIds": ["b", "d"],
            "mode": "all",
            "until": "review",
        }),
    );
    assert!(wait_guard.ok, "{:?}", wait_guard.error);
    assert_eq!(wait_guard.data.as_ref().unwrap()["standBy"], true);
    assert!(state.notify_handoff_parent_if_armed(&t_w3, "success"));
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t_coord)
            .unwrap()
            .status,
        BoardSessionStatus::Working
    );
    let guard_msgs = drain_session_inbox(&events_dir, &t_coord, "test");
    assert_eq!(guard_msgs.len(), 1);
    assert_eq!(guard_msgs[0].kind, SessionInboxKind::HandoffCompleted);
    assert!(
        guard_msgs[0]
            .body
            .contains("Previously completed in batch:")
    );
    assert!(guard_msgs[0].body.contains("- [b] review"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn contract_revision_broadcast_task_invariants_and_question_escalation() {
    use selt_runtime::cli_server::PendingCliCommand;
    use selt_shared::session_inbox::{SessionInboxKind, drain_session_inbox};
    use selt_terminal::state::TerminalTabKind;
    use serde_json::json;
    use std::sync::mpsc;

    let data_dir = temp_dir("contract-inv-q-data");
    let proj_dir = temp_dir("contract-inv-q-proj");
    fs::create_dir_all(proj_dir.join("src")).unwrap();
    fs::write(proj_dir.join("src/wal.rs"), "pub fn append() {}\n").unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();
    state.open_project_dir(&proj_dir).unwrap();

    let t_lead = state.terminals.seed_demo_tab("agent", b"lead\r\n");
    let t_worker = state.terminals.seed_demo_tab("agent", b"worker\r\n");
    let t_standalone = state.terminals.seed_demo_tab("agent", b"standalone\r\n");
    for (tid, sid, title) in [
        (&t_lead, "s-lead", "Lead"),
        (&t_worker, "s-worker", "Worker"),
        (&t_standalone, "s-standalone", "Standalone"),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.cwd = proj_dir.clone();
            tab.title = title.to_string();
            tab.kind = TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
        }
    }

    let send_cmd = |state: &mut AppState, cmd: serde_json::Value| {
        let (tx, rx) = mpsc::channel();
        state.handle_cli_command(PendingCliCommand {
            command: cmd,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. Add tasks with structured invariants; claim surfaces invariants on both claim and claim_next.
    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_lead,
            "replace": true,
            "tasks": [
                {
                    "id": "wal",
                    "text": "Implement WAL segment writer",
                    "paths": ["src/wal.rs"],
                    "invariants": [
                        "fsync segment before updating in-memory index",
                        "reject zero-length records with Err(InvalidRecord)"
                    ]
                },
                {
                    "id": "idx",
                    "text": "Build index lookup",
                    "invariants": ["never hold global lock during disk I/O"]
                }
            ]
        }),
    );
    assert!(add.ok, "{:?}", add.error);

    let claim1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_worker,
            "taskId": "wal",
        }),
    );
    assert!(claim1.ok, "{:?}", claim1.error);
    let claim1_msg = claim1.message.as_deref().unwrap_or("");
    assert!(claim1_msg.contains("Task invariants (must hold before review/done):"));
    assert!(claim1_msg.contains("fsync segment before updating in-memory index"));
    assert_eq!(
        claim1.data.as_ref().unwrap()["task"]["invariants"],
        json!([
            "fsync segment before updating in-memory index",
            "reject zero-length records with Err(InvalidRecord)"
        ])
    );

    let claim2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim_next",
            "sourceTerminalId": t_standalone,
        }),
    );
    assert!(claim2.ok, "{:?}", claim2.error);
    assert!(
        claim2
            .message
            .as_deref()
            .unwrap_or("")
            .contains("never hold global lock during disk I/O")
    );
    // Mark standalone board_session Done (idle) while it still owns open task "idx" to test
    // that contract v2+ reaches open task owners too.
    if let Some(entry) = state
        .plan_board_ui
        .board_sessions
        .iter_mut()
        .find(|s| s.terminal_id == t_standalone)
    {
        entry.status = selt_runtime::plan_board::BoardSessionStatus::Done;
    }

    // 2. Contract v1 -> v2 auto-broadcasts CONTRACT UPDATED to active workers AND open task owners,
    //    sets contractUpdated=true & previousRevision=1, and skips no-op reposts.
    let v1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_lead,
            "topic": "contract:wal-format",
            "kind": "contract",
            "message": "Header is [u32 len][u32 crc32]",
        }),
    );
    assert!(v1.ok, "{:?}", v1.error);
    assert_eq!(v1.data.as_ref().unwrap()["revision"], 1);
    assert_eq!(v1.data.as_ref().unwrap()["contractUpdated"], false);
    let _ = drain_session_inbox(&events_dir, &t_worker, "test");
    let _ = drain_session_inbox(&events_dir, &t_standalone, "test");

    let v2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_lead,
            "topic": "contract:wal-format",
            "kind": "contract",
            "message": "Header is [u32 len][u32 crc32][u64 epoch]",
        }),
    );
    assert!(v2.ok, "{:?}", v2.error);
    assert_eq!(v2.data.as_ref().unwrap()["revision"], 2);
    assert_eq!(v2.data.as_ref().unwrap()["contractUpdated"], true);
    assert_eq!(v2.data.as_ref().unwrap()["previousRevision"], 1);
    assert!(
        v2.message
            .as_deref()
            .unwrap_or("")
            .contains("Updated contract [contract:wal-format] (v1 -> v2")
    );

    let worker_v2 = drain_session_inbox(&events_dir, &t_worker, "test");
    assert_eq!(worker_v2.len(), 1);
    assert_eq!(worker_v2[0].kind, SessionInboxKind::BoardNote);
    assert!(
        worker_v2[0]
            .body
            .contains("CONTRACT UPDATED [contract:wal-format] (v1 -> v2, by Lead):")
    );
    assert!(worker_v2[0].body.contains("[u64 epoch]"));
    assert!(
        worker_v2[0]
            .body
            .contains("verify your files and tests against v2")
    );

    let standalone_v2 = drain_session_inbox(&events_dir, &t_standalone, "test");
    assert_eq!(standalone_v2.len(), 1);
    assert!(
        standalone_v2[0]
            .body
            .contains("CONTRACT UPDATED [contract:wal-format]")
    );

    // Idempotent v2 re-post reports contractUpdated: false and sends no duplicate mail.
    let v2_noop = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_lead,
            "topic": "contract:wal-format",
            "kind": "contract",
            "message": "Header is [u32 len][u32 crc32][u64 epoch]",
        }),
    );
    assert!(v2_noop.ok, "{:?}", v2_noop.error);
    assert_eq!(v2_noop.data.as_ref().unwrap()["contractUpdated"], false);
    assert!(drain_session_inbox(&events_dir, &t_worker, "test").is_empty());

    // 3. Question escalation interrupts StandBy coordinator WITHOUT discarding buffered batch
    //    outcomes, explains that plan_wait was interrupted, and filters via board_read(kind="question").
    let lead_wait = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_lead,
            "taskIds": ["wal", "idx"],
            "mode": "all",
            "until": "review",
        }),
    );
    assert!(lead_wait.ok, "{:?}", lead_wait.error);
    // Standalone submits "idx" for review while lead still awaits "wal" -> buffered (with invariants!).
    let rev_idx = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_standalone,
            "taskId": "idx",
            "reviewerTerminalId": t_lead,
            "summary": "Index lookup ready",
        }),
    );
    assert!(rev_idx.ok, "{:?}", rev_idx.error);
    assert_eq!(rev_idx.data.as_ref().unwrap()["batchedForWaiter"], true);
    assert!(drain_session_inbox(&events_dir, &t_lead, "test").is_empty());

    let q_post = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_worker,
            "topic": "question:wal-endianness",
            "kind": "question",
            "message": "Should epoch be encoded little-endian or big-endian?",
        }),
    );
    assert!(q_post.ok, "{:?}", q_post.error);
    let lead_q = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_q.len(), 1);
    assert!(
        lead_q[0]
            .body
            .contains("QUESTION [question:wal-endianness] (from Worker):")
    );
    assert!(lead_q[0].body.contains("little-endian or big-endian"));
    assert!(lead_q[0].body.contains("Previously completed in batch:"));
    assert!(lead_q[0].body.contains("- [idx] review"));
    assert!(
        lead_q[0]
            .body
            .contains("never hold global lock during disk I/O")
    );
    assert!(
        lead_q[0]
            .body
            .contains("plan_wait (mode=all, until=review) for [wal] was interrupted")
    );
    assert_eq!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .find(|s| s.terminal_id == t_lead)
            .unwrap()
            .status,
        selt_runtime::plan_board::BoardSessionStatus::Working
    );

    // Answering a question on the SAME topic with kind=contract must NOT falsely claim v1 -> v2 contract update.
    let q_to_contract = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_lead,
            "topic": "question:wal-endianness",
            "kind": "contract",
            "message": "Epoch is always little-endian u64.",
        }),
    );
    assert!(q_to_contract.ok, "{:?}", q_to_contract.error);
    assert_eq!(
        q_to_contract.data.as_ref().unwrap()["contractUpdated"],
        false
    );
    let _ = drain_session_inbox(&events_dir, &t_worker, "test");
    let _ = drain_session_inbox(&events_dir, &t_standalone, "test");

    // Post a separate question so board_read(kind="question") filter is exercised too.
    let q_post2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_post",
            "sourceTerminalId": t_worker,
            "topic": "question:wal-crc",
            "kind": "question",
            "message": "CRC32C or IEEE CRC32?",
        }),
    );
    assert!(q_post2.ok, "{:?}", q_post2.error);
    let _ = drain_session_inbox(&events_dir, &t_lead, "test");

    let read_q = send_cmd(
        &mut state,
        json!({
            "type": "plan_board_read",
            "sourceTerminalId": t_lead,
            "kind": "question",
        }),
    );
    assert!(read_q.ok, "{:?}", read_q.error);
    let q_notes = read_q.data.as_ref().unwrap()["notes"].as_array().unwrap();
    assert_eq!(q_notes.len(), 1);
    assert_eq!(q_notes[0]["kind"], "question");

    // 4. Review submit & reopen both carry task invariants automatically (lead is already Working).
    let rev = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "wal",
            "reviewerTerminalId": t_lead,
            "summary": "Implemented WAL",
        }),
    );
    assert!(rev.ok, "{:?}", rev.error);
    let lead_rev = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_rev.len(), 1);
    assert!(
        lead_rev[0]
            .body
            .contains("fsync segment before updating in-memory index")
    );

    let reopen = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_lead,
            "taskId": "wal",
            "outcome": "reopen",
            "message": "Missing zero-length record check",
        }),
    );
    assert!(reopen.ok, "{:?}", reopen.error);
    let worker_reopen = drain_session_inbox(&events_dir, &t_worker, "test");
    assert_eq!(worker_reopen.len(), 1);
    assert!(
        worker_reopen[0]
            .body
            .contains("reject zero-length records with Err(InvalidRecord)")
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn plan_submit_review_cross_model_reviewer_spawns_reuses_and_respects_review_waiters() {
    use selt_runtime::plan_board::BoardSessionStatus;
    use selt_shared::session_inbox::drain_session_inbox;
    use serde_json::json;
    use std::sync::{Arc, Mutex};

    let data_dir = temp_dir("cross-model-reviewer-data");
    let proj_dir = temp_dir("cross-model-reviewer-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();

    let seed_agent_tab = |state: &mut AppState, title: &str, sid: &str| {
        let tid = state.terminals.seed_demo_tab(title, b"ready\r\n");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.to_string()),
                session_file: None,
            };
            tab.cwd = proj_dir.clone();
        }
        tid
    };

    let t_lead = seed_agent_tab(&mut state, "Lead", "sess-lead");
    let t_worker = seed_agent_tab(&mut state, "Worker", "sess-worker");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == t_worker) {
        tab.handoff_parent = Some(selt_terminal::state::TerminalHandoffParent {
            terminal_id: t_lead.clone(),
            session_id: Some("sess-lead".to_string()),
            notify_on_settle: true,
        });
    }

    let send_cmd = |state: &mut AppState, command: serde_json::Value| {
        let (tx, rx) = std::sync::mpsc::channel();
        state.handle_cli_command(selt_runtime::cli_server::PendingCliCommand {
            command,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. Add two tasks with cross-model reviewer routing:
    //    - `t1`: `reviewerTarget = "claude"`, `reviewerModel = "claude-opus-4-6"`, with invariant.
    //    - `t2`: `reviewerTarget = "codex"` (will be gated by a StandBy(until="review") waiter first).
    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": t_lead,
            "tasks": [
                {
                    "id": "t1",
                    "text": "Implement WAL writer",
                    "paths": ["src/wal.rs"],
                    "invariants": ["fsync before index update"],
                    "reviewerTarget": "claude",
                    "reviewerModel": "claude-opus-4-6"
                },
                {
                    "id": "t2",
                    "text": "Implement CLI flags",
                    "paths": ["src/cli.rs"],
                    "reviewerTarget": "codex"
                }
            ],
            "replace": true,
        }),
    );
    assert!(add.ok, "{:?}", add.error);
    assert_eq!(
        state.plan_board_ui.tasks[0].reviewer_target.as_deref(),
        Some("claude")
    );
    assert_eq!(
        state.plan_board_ui.tasks[0].reviewer_model.as_deref(),
        Some("claude-opus-4-6")
    );

    // 2. Worker claims t1 and coordinator waits with `until="done"` (must NOT suppress auto-spawn!).
    let claim1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_worker,
            "taskId": "t1",
        }),
    );
    assert!(claim1.ok, "{:?}", claim1.error);
    let wait_done = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_lead,
            "taskIds": ["t1"],
            "until": "done",
        }),
    );
    assert!(wait_done.ok, "{:?}", wait_done.error);
    assert_eq!(wait_done.data.as_ref().unwrap()["standBy"], true);

    // Install deterministic test reviewer spawner so tests never depend on host CLIs.
    let spawn_log: Arc<Mutex<Vec<crate::plan_board_panel::TestReviewerSpawnArgs>>> =
        Arc::new(Mutex::new(Vec::new()));
    let spawn_log_clone = spawn_log.clone();
    let proj_dir_for_spawner = proj_dir.clone();
    state.plan_board_ui.test_reviewer_spawner = Some(Box::new(move |s, args| {
        spawn_log_clone.lock().unwrap().push(args.clone());
        let tid = s.terminals.seed_demo_tab(&args.title, b"reviewer\r\n");
        let sid = format!("sess-rev-{}", spawn_log_clone.lock().unwrap().len());
        if let Some(tab) = s.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.clone()),
                session_file: None,
            };
            tab.cwd = proj_dir_for_spawner.clone();
        }
        Ok((tid, Some(sid), args.title.clone()))
    }));

    // 3. Round 1 submit review without explicit reviewer (including legacy `hop: 0` from older client)
    //    -> auto-spawns cross-model reviewer!
    let r1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "t1",
            "hop": 0,
            "summary": "Implemented WAL writer and unit tests",
        }),
    );
    assert!(r1.ok, "{:?}", r1.error);
    let r1_data = r1.data.as_ref().unwrap();
    assert_eq!(r1_data["notifiedReviewer"], true);
    assert_eq!(r1_data["reviewRound"], 1);
    let spawned_rev = &r1_data["spawnedReviewer"];
    let t_rev = spawned_rev["terminalId"].as_str().unwrap().to_string();
    assert_eq!(spawned_rev["target"], "claude");
    assert_eq!(spawned_rev["model"], "claude-opus-4-6");
    assert_eq!(
        state.plan_board_ui.tasks[0].reviewer_terminal_id.as_deref(),
        Some(t_rev.as_str())
    );

    // Worker settling cleanly after handing off to the live cross-model reviewer MUST NOT
    // prematurely wake coordinator `t_lead` waiting with `until="done"`.
    assert!(!state.notify_handoff_parent_if_armed(&t_worker, "success"));
    assert!(drain_session_inbox(&events_dir, &t_lead, "test").is_empty());
    assert!(
        state
            .plan_board_ui
            .board_sessions
            .iter()
            .any(|s| s.terminal_id == t_lead && s.status == BoardSessionStatus::StandBy)
    );

    // Verify reviewer tab is parented to coordinator (`t_lead`) with `notify_on_settle: false`.
    let rev_tab = state.terminals.tabs.iter().find(|t| t.id == t_rev).unwrap();
    let hp = rev_tab.handoff_parent.as_ref().unwrap();
    assert_eq!(hp.terminal_id, t_lead);
    assert!(!hp.notify_on_settle);

    // Verify the initial prompt and all `TestReviewerSpawnArgs` fields.
    {
        let log = spawn_log.lock().unwrap();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].project_key, state.active_project_key());
        assert_eq!(log[0].parent_tid, t_lead);
        assert_eq!(log[0].target, "claude");
        assert_eq!(log[0].model.as_deref(), Some("claude-opus-4-6"));
        assert!(log[0].title.contains("Review [t1]"));
        assert!(log[0].prompt.contains("fsync before index update"));
        assert!(
            log[0]
                .prompt
                .contains("Implemented WAL writer and unit tests")
        );
        assert!(log[0].prompt.contains("plan_complete"));
        assert!(log[0].prompt.contains("outcome=\"reopen\""));
    }

    // 4. Reviewer reopens t1 -> worker gets findings -> worker resubmits Round 2 (with `hop: 1`) ->
    //    Priority 2 reuses the SAME live reviewer tab (NO second spawn!).
    let reopen = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_rev,
            "taskId": "t1",
            "outcome": "reopen",
            "message": "src/wal.rs:42 missing fsync before rename",
        }),
    );
    assert!(reopen.ok, "{:?}", reopen.error);
    let _ = drain_session_inbox(&events_dir, &t_worker, "test");

    let r2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "t1",
            "hop": 1,
            "summary": "Added fsync before rename and regression test",
        }),
    );
    assert!(r2.ok, "{:?}", r2.error);
    let r2_data = r2.data.as_ref().unwrap();
    assert_eq!(r2_data["notifiedReviewer"], true);
    assert_eq!(r2_data["reviewRound"], 2);
    assert!(r2_data.get("spawnedReviewer").is_none());
    assert_eq!(spawn_log.lock().unwrap().len(), 1);
    let rev_inbox = drain_session_inbox(&events_dir, &t_rev, "test");
    assert_eq!(rev_inbox.len(), 1);
    assert!(rev_inbox[0].body.contains("round 2"));
    assert!(
        rev_inbox[0]
            .body
            .contains("Added fsync before rename and regression test")
    );

    // 5. Reviewer marks t1 done -> coordinator waiting `until="done"` wakes up!
    let done = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_rev,
            "taskId": "t1",
            "outcome": "done",
        }),
    );
    assert!(done.ok, "{:?}", done.error);
    let lead_inbox = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_inbox.len(), 1);
    assert!(lead_inbox[0].body.contains("t1"));

    // 6. StandBy(until="review") waiter MUST suppress competing cross-model auto-spawn.
    let claim2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": t_worker,
            "taskId": "t2",
        }),
    );
    assert!(claim2.ok, "{:?}", claim2.error);
    let wait_rev = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_lead,
            "taskIds": ["t2"],
            "until": "review",
        }),
    );
    assert!(wait_rev.ok, "{:?}", wait_rev.error);
    assert_eq!(wait_rev.data.as_ref().unwrap()["standBy"], true);
    let r_t2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "t2",
            "hop": 1,
            "summary": "Implemented CLI flags",
        }),
    );
    assert!(r_t2.ok, "{:?}", r_t2.error);
    assert!(r_t2.data.as_ref().unwrap().get("spawnedReviewer").is_none());
    assert_eq!(spawn_log.lock().unwrap().len(), 1);
    let lead_rev_wake = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_rev_wake.len(), 1);
    assert!(lead_rev_wake[0].body.contains("t2"));

    // 7. Spawn failure is non-fatal AND wakes a coordinator waiting `until="done"` (no deadlock!).
    let reopen2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": t_lead,
            "taskId": "t2",
            "outcome": "reopen",
            "message": "Need help flag test",
        }),
    );
    assert!(reopen2.ok, "{:?}", reopen2.error);
    let _ = drain_session_inbox(&events_dir, &t_worker, "test");
    let wait_done_t2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_lead,
            "taskIds": ["t2"],
            "until": "done",
        }),
    );
    assert!(wait_done_t2.ok, "{:?}", wait_done_t2.error);
    assert_eq!(wait_done_t2.data.as_ref().unwrap()["standBy"], true);

    state.plan_board_ui.test_reviewer_spawner = Some(Box::new(|_, _| {
        Err("External CLI 'codex' is not installed".to_string())
    }));
    let r_fail = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": t_worker,
            "taskId": "t2",
            "hop": 1,
            "summary": "Added help flag test",
        }),
    );
    assert!(r_fail.ok, "{:?}", r_fail.error);
    let fail_data = r_fail.data.as_ref().unwrap();
    assert_eq!(fail_data["notifiedReviewer"], false);
    assert!(
        fail_data["reviewerSpawnError"]
            .as_str()
            .unwrap()
            .contains("not installed")
    );
    assert_eq!(state.plan_board_ui.tasks[1].state, PlanTaskState::Review);
    let lead_fail_wake = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_fail_wake.len(), 1);
    assert!(
        lead_fail_wake[0]
            .body
            .contains("reviewer spawn for 'codex' failed")
    );

    // 8. If an assigned reviewer tab exits while coordinator waits `until="done"`, wake coordinator!
    state.plan_board_ui.tasks[1].reviewer_terminal_id = Some(t_rev.clone());
    let wait_done_exit = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_wait",
            "sourceTerminalId": t_lead,
            "taskIds": ["t2"],
            "until": "done",
        }),
    );
    assert!(wait_done_exit.ok, "{:?}", wait_done_exit.error);
    state.wake_plan_waiters_for_exited_terminal(&t_rev, "exited (code 1)");
    let lead_exit_wake = drain_session_inbox(&events_dir, &t_lead, "test");
    assert_eq!(lead_exit_wake.len(), 1);
    assert!(lead_exit_wake[0].body.contains("reviewer tab"));
    assert!(lead_exit_wake[0].body.contains("exited (code 1)"));

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}

#[test]
fn peer_pair_hops_bilateral_disk_edit_reset_isolation_and_zero_edit_ping_pong_guard() {
    use selt_shared::session_inbox::{
        MAX_NO_PROGRESS_HOPS, SessionInboxKind, SessionInboxMessage, drain_session_inbox,
    };
    use serde_json::json;

    let data_dir = temp_dir("pair-hops-bilateral-data");
    let proj_dir = temp_dir("pair-hops-bilateral-proj");
    let mut state = AppState::with_data_dir(data_dir.clone());
    state.open_project_dir(&proj_dir).unwrap();
    let events_dir = state.terminals.events_dir().unwrap().clone();
    fs::create_dir_all(&events_dir).unwrap();

    // Pure external CLI orchestrator (never edits files itself) + 4 workers (2 Agent, 2 External).
    let ext_orch = state.terminals.seed_demo_tab("Orch", b"orch\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == ext_orch) {
        tab.kind = selt_terminal::state::TerminalTabKind::ExternalCli {
            id: "claude".into(),
            label: "Claude Code".into(),
            program: "claude".into(),
            session_id: Some("orch-sid".into()),
        };
        tab.hooks_installed = true;
        tab.hooks_seen = true;
        tab.cwd = proj_dir.clone();
    }
    let mut seed_agent = |title: &str, sid: &str| {
        let tid = state.terminals.seed_demo_tab(title, b"w\r\n");
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == tid) {
            tab.kind = selt_terminal::state::TerminalTabKind::Agent {
                session_id: Some(sid.into()),
                session_file: None,
            };
            tab.cwd = proj_dir.clone();
        }
        tid
    };
    let w1 = seed_agent("Worker 1", "sid-w1");
    let w2 = seed_agent("Worker 2", "sid-w2");
    let w3 = seed_agent("Worker 3", "sid-w3");
    let w4 = seed_agent("Worker 4", "sid-w4");

    let send_cmd = |state: &mut AppState, command: serde_json::Value| {
        let (tx, rx) = std::sync::mpsc::channel();
        state.handle_cli_command(selt_runtime::cli_server::PendingCliCommand {
            command,
            reply_tx: tx,
        });
        rx.recv().unwrap()
    };

    // 1. Pure orchestrator coordinates 4 distinct workers in sequence -> all succeed at hop 1.
    for (idx, w) in [&w1, &w2, &w3, &w4].iter().enumerate() {
        let resp = send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": ext_orch,
                "targetTerminalId": w,
                "message": format!("task spec {idx}"),
            }),
        );
        assert!(resp.ok, "send to worker {idx} failed: {:?}", resp.error);
        assert_eq!(resp.data.unwrap()["hop"].as_u64(), Some(1));
    }

    // 2. Drive BOTH `(ext_orch, w1)` and `(ext_orch, w2)` to MAX_NO_PROGRESS_HOPS without edits.
    for step in 2..=MAX_NO_PROGRESS_HOPS {
        let r1 = send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": ext_orch,
                "targetTerminalId": w1,
                "message": format!("w1 ping {step}"),
            }),
        );
        assert!(r1.ok, "{:?}", r1.error);
        let r2 = send_cmd(
            &mut state,
            json!({
                "type": "session_send",
                "sourceTerminalId": ext_orch,
                "targetTerminalId": w2,
                "message": format!("w2 ping {step}"),
            }),
        );
        assert!(r2.ok, "{:?}", r2.error);
    }
    // Both `(ext_orch, w1)` and `(ext_orch, w2)` are now capped, while `w3` is still at hop 1!
    let blocked_w1 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": ext_orch,
            "targetTerminalId": w1,
            "message": "w1 blocked",
        }),
    );
    assert!(!blocked_w1.ok);
    let ok_w3 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": ext_orch,
            "targetTerminalId": w3,
            "message": "w3 unaffected",
        }),
    );
    assert!(ok_w3.ok, "{:?}", ok_w3.error);
    assert_eq!(ok_w3.data.unwrap()["hop"].as_u64(), Some(2));

    // 3. Bilateral edit reset: `w1` edits a file on disk (`ToolEnd`), NOT `ext_orch`.
    //    `(ext_orch, w1)` resets bilaterally to 0 so `ext_orch` can message `w1` again at hop 1,
    //    WHILE `(ext_orch, w2)` (no edits on either side) remains strictly blocked!
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: w1.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "edit_file".into(),
            ok: true,
            path: Some("src/wal.rs".into()),
        },
    });
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(&ext_orch, &w1),
        0
    );
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(&ext_orch, &w2),
        MAX_NO_PROGRESS_HOPS
    );
    let unblocked_w1 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": ext_orch,
            "targetTerminalId": w1,
            "message": "w1 follow-up after disk edit",
        }),
    );
    assert!(unblocked_w1.ok, "{:?}", unblocked_w1.error);
    assert_eq!(unblocked_w1.data.unwrap()["hop"].as_u64(), Some(1));

    let still_blocked_w2 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": ext_orch,
            "targetTerminalId": w2,
            "message": "w2 still blocked",
        }),
    );
    assert!(!still_blocked_w2.ok);

    // 4. Native Selt Agent worker `w1` sends a DM to another Selt Agent `w4` after editing disk ->
    //    host propagates bilateral edit progress (`hop == 0` + `touched_paths = ["src/wal.rs"]`).
    let _ = drain_session_inbox(&events_dir, &w4, "test");
    let w1_to_w4 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": w1,
            "targetTerminalId": w4,
            "message": "Finished editing src/wal.rs",
        }),
    );
    assert!(w1_to_w4.ok, "{:?}", w1_to_w4.error);
    let w4_msgs = drain_session_inbox(&events_dir, &w4, "test");
    assert_eq!(w4_msgs.len(), 1);
    assert_eq!(w4_msgs[0].hop, 0);
    assert!(w4_msgs[0].peer_made_progress);
    assert_eq!(w4_msgs[0].touched_paths, vec!["src/wal.rs".to_string()]);

    // A second zero-edit DM from `w1` to `w4` does NOT double-reset (`peer_made_progress == false`).
    let w1_to_w4_second = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": w1,
            "targetTerminalId": w4,
            "message": "Second message with no new edit",
        }),
    );
    assert!(w1_to_w4_second.ok, "{:?}", w1_to_w4_second.error);
    let w4_msgs2 = drain_session_inbox(&events_dir, &w4, "test");
    assert_eq!(w4_msgs2.len(), 1);
    assert!(!w4_msgs2[0].peer_made_progress);
    assert!(w4_msgs2[0].touched_paths.is_empty());

    // Capped native `selt-agent` (`hop: 5`) is blocked when peer did NOT edit, and unlocked
    // at `hop: 1` when peer makes an unpathed `patch` edit on disk!
    let capped_rejected = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": w4,
            "targetTerminalId": w1,
            "hop": MAX_NO_PROGRESS_HOPS + 1,
            "message": "must fail without peer edit",
        }),
    );
    assert!(!capped_rejected.ok);
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: w1.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "patch".into(),
            ok: true,
            path: None,
        },
    });
    let capped_unlocked = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": w4,
            "targetTerminalId": w1,
            "hop": MAX_NO_PROGRESS_HOPS + 1,
            "message": "unlocked after unpathed patch edit",
        }),
    );
    assert!(capped_unlocked.ok, "{:?}", capped_unlocked.error);
    assert_eq!(capped_unlocked.data.unwrap()["hop"].as_u64(), Some(1));

    // Unpathed `patch` edit still propagates `peer_made_progress = true` and `hop = 0` on DM.
    state.handle_sidecar_workflow_event(&SidecarEvent {
        terminal_id: w1.clone(),
        generation: 1,
        kind: SidecarEventKind::ToolEnd {
            name: "patch".into(),
            ok: true,
            path: None,
        },
    });
    let _ = drain_session_inbox(&events_dir, &w4, "test");
    let w1_patch_dm = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": w1,
            "targetTerminalId": w4,
            "message": "Patched via unified diff",
        }),
    );
    assert!(w1_patch_dm.ok, "{:?}", w1_patch_dm.error);
    assert_eq!(w1_patch_dm.data.unwrap()["hop"].as_u64(), Some(0));
    let w4_patch_msgs = drain_session_inbox(&events_dir, &w4, "test");
    assert_eq!(w4_patch_msgs.len(), 1);
    assert_eq!(w4_patch_msgs[0].hop, 0);
    assert!(w4_patch_msgs[0].peer_made_progress);

    // 5. True zero-edit ping-pong across `send` + `plan_submit_review` + `reopen` shares one pair
    //    and trips `MAX_NO_PROGRESS_HOPS` strictly.
    let add = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": w4,
            "tasks": [{ "id": "pp", "text": "Ping pong task" }],
            "replace": true,
        }),
    );
    assert!(add.ok, "{:?}", add.error);
    let claim = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_claim",
            "sourceTerminalId": w3,
            "taskId": "pp",
        }),
    );
    assert!(claim.ok, "{:?}", claim.error);
    // `(ext_orch, w3)` is currently at hop 2. Submit zero-edit review from `w3` to `ext_orch` (hop 3),
    // then `ext_orch` reopens (hop 4), then `ext_orch` tries to send -> blocked at hop 5!
    let zero_rev = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": w3,
            "taskId": "pp",
            "reviewerTerminalId": ext_orch,
            "hop": 3,
            "summary": "No edits yet",
        }),
    );
    assert!(zero_rev.ok, "{:?}", zero_rev.error);
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(&ext_orch, &w3),
        3
    );
    let reopen_4 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": ext_orch,
            "taskId": "pp",
            "outcome": "reopen",
            "message": "Still needs code",
        }),
    );
    assert!(reopen_4.ok, "{:?}", reopen_4.error);
    assert_eq!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .effective_hop_for_peer(&ext_orch, &w3),
        4
    );
    let blocked_w3 = send_cmd(
        &mut state,
        json!({
            "type": "session_send",
            "sourceTerminalId": ext_orch,
            "targetTerminalId": w3,
            "message": "hop 5 must block",
        }),
    );
    assert!(!blocked_w3.ok);

    // 6. Per-pair inbox gating: `ext_orch` holds back non-exempt message from capped `w2`,
    //    while allowing a fresh message from `w1`!
    let mut from_w2 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "from capped w2");
    from_w2.from_terminal_id = Some(w2.clone());
    from_w2.hop = MAX_NO_PROGRESS_HOPS;
    let mut from_w1 = SessionInboxMessage::new(SessionInboxKind::SessionMessage, "from active w1");
    from_w1.from_terminal_id = Some(w1.clone());
    from_w1.hop = 1;
    assert!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .is_message_blocked_for_terminal(&ext_orch, &from_w2, false)
    );
    assert!(
        !state
            .plan_board_ui
            .peer_hop_tracker
            .is_message_blocked_for_terminal(&ext_orch, &from_w1, false)
    );

    // 6b. In-flight final allowed hop (4) sent BY a worker TO `ext_orch` must still be
    //     deliverable to `ext_orch`, and only block subsequent messages after delivery.
    let mut hop4_from_w4 =
        SessionInboxMessage::new(SessionInboxKind::SessionMessage, "Final hop 4 to ext_orch");
    hop4_from_w4.from_terminal_id = Some(w4.clone());
    hop4_from_w4.hop = MAX_NO_PROGRESS_HOPS;
    state
        .plan_board_ui
        .peer_hop_tracker
        .record_peer_hop(&w4, &ext_orch, MAX_NO_PROGRESS_HOPS);
    assert!(
        !state
            .plan_board_ui
            .peer_hop_tracker
            .is_message_blocked_for_terminal(&ext_orch, &hop4_from_w4, false),
        "hop 4 from w4 must not be black-holed before ext_orch receives it"
    );
    state
        .plan_board_ui
        .peer_hop_tracker
        .apply_inbox_batch(&ext_orch, std::slice::from_ref(&hop4_from_w4));
    assert!(
        state
            .plan_board_ui
            .peer_hop_tracker
            .is_message_blocked_for_terminal(&ext_orch, &hop4_from_w4, false),
        "subsequent zero-edit messages from w4 must be blocked once hop 4 is delivered"
    );

    // 7. Priority-2 zero-edit `plan_submit_review` (omitting reviewerTerminalId) + `reopen`
    //    between `selt-agent` (`w1`) and `ext_orch` strictly escalates and hits MAX_NO_PROGRESS_HOPS
    //    without downgrading hops back to 1.
    let add2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_add",
            "sourceTerminalId": w4,
            "tasks": [{ "id": "p2", "text": "Priority 2 loop guard task" }],
            "replace": true,
        }),
    );
    assert!(add2.ok, "{:?}", add2.error);
    assert!(
        send_cmd(
            &mut state,
            json!({
                "type": "plan_task_claim",
                "sourceTerminalId": w1,
                "taskId": "p2",
            }),
        )
        .ok
    );
    // Reset `(ext_orch, w1)` cleanly before starting the 4-hop ping-pong.
    state.reset_external_peer_pair_hops(&ext_orch, &w1);
    let p2_r1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": w1,
            "taskId": "p2",
            "reviewerTerminalId": ext_orch,
            "hop": 1,
            "summary": "Round 1 zero-edit",
        }),
    );
    assert!(p2_r1.ok, "{:?}", p2_r1.error);
    assert_eq!(p2_r1.data.as_ref().unwrap()["hop"].as_u64(), Some(1));
    let p2_reopen1 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": ext_orch,
            "taskId": "p2",
            "outcome": "reopen",
            "message": "Needs real edits (hop 2)",
        }),
    );
    assert!(p2_reopen1.ok, "{:?}", p2_reopen1.error);
    assert_eq!(p2_reopen1.data.as_ref().unwrap()["hop"].as_u64(), Some(2));
    // Worker omits `reviewerTerminalId` (Priority 2 reuse) and sends `hop: 1` -> host enforces hop 3!
    let p2_r2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": w1,
            "taskId": "p2",
            "hop": 1,
            "summary": "Round 2 still zero-edit",
        }),
    );
    assert!(p2_r2.ok, "{:?}", p2_r2.error);
    assert_eq!(p2_r2.data.as_ref().unwrap()["hop"].as_u64(), Some(3));
    let p2_reopen2 = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_complete",
            "sourceTerminalId": ext_orch,
            "taskId": "p2",
            "outcome": "reopen",
            "message": "Still zero edits (hop 4)",
        }),
    );
    assert!(p2_reopen2.ok, "{:?}", p2_reopen2.error);
    assert_eq!(p2_reopen2.data.as_ref().unwrap()["hop"].as_u64(), Some(4));
    let p2_r3_blocked = send_cmd(
        &mut state,
        json!({
            "type": "plan_task_submit_review",
            "sourceTerminalId": w1,
            "taskId": "p2",
            "hop": 1,
            "summary": "Round 3 must trip loop guard at hop 5",
        }),
    );
    assert!(!p2_r3_blocked.ok);

    // 8. Closing `w2` garbage-collects all pair entries containing `w2`.
    let w2_idx = state
        .terminals
        .tabs
        .iter()
        .position(|t| t.id == w2)
        .unwrap();
    state.close_terminal_tab_by_index(w2_idx);
    assert!(
        !state
            .plan_board_ui
            .peer_hop_tracker
            .has_any_entry_for_terminal(&w2)
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
}
