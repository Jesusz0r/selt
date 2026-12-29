use std::fs;
use std::time::{Duration, Instant};

use rune::{Key, KeyEvent};
use selt_runtime::plan_board::{BoardSessionEntry, BoardSessionStatus, PlanTask, PlanTaskState};
use selt_runtime::scheduler::{NewScheduledTask, TaskSchedule};
use selt_runtime::verify::VerifyState;
use selt_shared::bg_jobs::{
    BG_JOB_VERSION, BgJobManifest, BgJobStatus, bg_job_log_path, bg_job_stop_requested,
    write_bg_job_manifest,
};
use selt_shared::subagent_approval::SubagentApprovalRequest;
use selt_shared::subagent_wire::{
    SUBAGENT_TASK_VERSION, SubagentOutcome, SubagentResultFile, SubagentTaskFile,
    append_subagent_trace_event, subagent_live_file_name, write_subagent_marker,
    write_subagent_result_file, write_subagent_task_file,
};
use selt_shared::usage::UsageTotals;
use selt_terminal::state::{TerminalHandoffParent, TerminalTabKind};

use crate::app::{ActiveModal, AppState, RightPane};
use crate::subagent_inspector::{
    InspectorDetailPayload, InspectorItemKind, SubagentInspectorMode, refresh_active_bg_job_counts,
};
use crate::tests::{temp_dir, test_runtime_with};

#[test]
fn desktop_inspector_lists_inspects_redacts_and_stops_background_commands_and_updates_strip() {
    let data_dir = temp_dir("insp-bgjob-data");
    let proj_dir = temp_dir("insp-bgjob-proj");
    let events_dir = temp_dir("insp-bgjob-events");
    fs::create_dir_all(&events_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
    state.open_project_dir(&proj_dir).unwrap();
    let secret = "sk-live-secret-bg-9999";
    state
        .secret_vault
        .store("BG_TOKEN", "test", secret, 1_000)
        .unwrap();

    let parent_tid = state.terminals.seed_demo_tab("Lead Agent", b"ready\r\n");
    if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == parent_tid) {
        tab.kind = TerminalTabKind::Agent {
            session_id: Some("sess-lead".to_string()),
            session_file: None,
        };
    }

    let manifest = BgJobManifest {
        version: BG_JOB_VERSION,
        job_id: "bgcmd-1".to_string(),
        terminal_id: parent_tid.clone(),
        run_id: Some("bg-1".to_string()),
        owner_pid: std::process::id(),
        pid: std::process::id(),
        pgid: std::process::id(),
        command: format!("npm run dev --token={secret}"),
        cwd: proj_dir.to_string_lossy().into_owned(),
        started_at: 2_000,
        ended_at: None,
        exit_code: None,
        status: BgJobStatus::Running,
    };
    write_bg_job_manifest(&events_dir, &manifest).unwrap();
    fs::write(
        bg_job_log_path(&events_dir, &parent_tid, "bgcmd-1").unwrap(),
        format!("booting...\nlistening on :3000 token={secret}\n"),
    )
    .unwrap();

    refresh_active_bg_job_counts(&mut state);
    assert_eq!(
        state
            .subagent_inspector
            .active_bg_job_count_for(&parent_tid),
        1
    );

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Footer strip reflects the active background command with a real live status dot.
    assert!(rt.presented("activity-subagent-strip").is_some());
    assert!(rt.presented("activity-subagent-strip-live-dot").is_some());

    // Open inspector via command and confirm redacted BgJob appears under BACKGROUND COMMANDS.
    rt.update(|s, tx| s.run_command("inspect-subagents", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("subagent-inspector-section-bg-jobs").is_some());
    assert_eq!(rt.state.subagent_inspector.items.len(), 1);
    match &rt.state.subagent_inspector.items[0].kind {
        InspectorItemKind::BgJob { summary, .. } => {
            assert_eq!(summary.manifest.job_id, "bgcmd-1");
            assert!(!summary.manifest.command.contains(secret));
            assert!(
                !summary
                    .latest_output
                    .as_deref()
                    .unwrap_or("")
                    .contains(secret)
            );
        }
        other => panic!("expected BgJob item, got {other:?}"),
    }

    // Enter drills into BgJob Detail, arms follow-tail on active job, and redacts output.
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.subagent_inspector.mode,
        SubagentInspectorMode::Detail
    );
    assert!(rt.state.subagent_inspector.detail_follow);
    assert!(rt.presented("subagent-inspector-following-pill").is_some());
    assert!(rt.presented("subagent-inspector-stop").is_some());
    match &rt.state.subagent_inspector.detail {
        Some(InspectorDetailPayload::BgJob(d)) => {
            assert!(d.output.contains("listening on :3000"));
            assert!(!d.output.contains(secret));
        }
        other => panic!("expected BgJob detail payload, got {other:?}"),
    }

    // 'f' toggles follow-tail off and back on.
    rt.key(KeyEvent::from(Key::Text("f".into())));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.subagent_inspector.detail_follow);
    assert!(rt.presented("subagent-inspector-following-pill").is_none());
    rt.key(KeyEvent::from(Key::Text("f".into())));
    rt.frame(1.0 / 60.0);
    assert!(rt.state.subagent_inspector.detail_follow);

    // 'x' requests stop via canonical `.stop` marker without blocking UI I/O.
    rt.key(KeyEvent::from(Key::Text("x".into())));
    rt.frame(1.0 / 60.0);
    assert!(bg_job_stop_requested(&events_dir, &parent_tid, "bgcmd-1"));
    assert!(
        rt.state
            .subagent_inspector
            .stop_requested_bg_keys
            .contains(&format!("bg-{parent_tid}-bgcmd-1"))
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
    let _ = fs::remove_dir_all(&events_dir);
}

#[test]
fn desktop_inspector_surfaces_verify_runs_and_opens_checks() {
    let data_dir = temp_dir("insp-verify-data");
    let proj_dir = temp_dir("insp-verify-proj");
    let events_dir = temp_dir("insp-verify-events");
    fs::create_dir_all(&events_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("Lead Agent", b"ready\r\n");
    let gen_id = state.terminals.tabs[0].generation;
    state
        .verify
        .start_verify(
            &tid,
            gen_id,
            proj_dir.clone(),
            Some("echo verify-inspector-ok"),
            false,
        )
        .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if state.verify.poll() && state.verify.info_for(&tid).state == VerifyState::Pass {
            break;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    assert_eq!(state.verify.info_for(&tid).state, VerifyState::Pass);

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    rt.update(|s, tx| s.run_command("inspect-subagents", tx));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("subagent-inspector-section-verify").is_some());
    assert_eq!(rt.state.subagent_inspector.items.len(), 1);
    assert!(matches!(
        rt.state.subagent_inspector.items[0].kind,
        InspectorItemKind::VerifyRun { .. }
    ));

    // Enter drills into Verify detail and shows Open Checks primary button.
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("subagent-inspector-open-checks").is_some());
    assert!(matches!(
        rt.state.subagent_inspector.detail,
        Some(InspectorDetailPayload::Verify { ref raw_text, .. })
            if raw_text.contains("verify-inspector-ok")
    ));

    // Enter again closes inspector and opens the Checks right pane.
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.subagent_inspector.open);
    assert_eq!(rt.state.active_modal, ActiveModal::None);
    assert_eq!(rt.state.right_pane, RightPane::Checks);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
    let _ = fs::remove_dir_all(&events_dir);
}

#[test]
fn desktop_inspector_shows_usage_error_copy_button_and_inline_subagent_approvals() {
    let data_dir = temp_dir("insp-approval-data");
    let proj_dir = temp_dir("insp-approval-proj");
    let events_dir = temp_dir("insp-approval-events");
    fs::create_dir_all(&events_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
    state.open_project_dir(&proj_dir).unwrap();
    let tid = state.terminals.seed_demo_tab("Lead Agent", b"ready\r\n");

    let mk_task = |run_id: &str, task: &str, created_at: u64| SubagentTaskFile {
        version: SUBAGENT_TASK_VERSION,
        run_id: run_id.to_string(),
        task: task.to_string(),
        brief: format!("Brief for {run_id}"),
        resume_run_id: None,
        provider: "anthropic".to_string(),
        model: "claude-sonnet-4-5".to_string(),
        protocol: "anthropic-messages".to_string(),
        effort: "high".to_string(),
        paths: vec!["src/lib.rs".to_string()],
        permission_mode: "ask".to_string(),
        read_only: false,
        parent_terminal_id: tid.clone(),
        cwd: proj_dir.to_string_lossy().into_owned(),
        depth: 1,
        user_requested: false,
        created_at,
    };

    write_subagent_task_file(&events_dir, &mk_task("bg-live", "Run migration", 2_000)).unwrap();
    write_subagent_marker(
        &events_dir,
        subagent_live_file_name(&tid, "bg-live").as_deref(),
    );

    write_subagent_task_file(&events_dir, &mk_task("bg-failed", "Build release", 3_000)).unwrap();
    append_subagent_trace_event(
        &events_dir,
        &tid,
        "bg-failed",
        "assistant",
        None,
        "Step 1",
        None,
    );
    append_subagent_trace_event(
        &events_dir,
        &tid,
        "bg-failed",
        "assistant",
        None,
        "Step 2",
        None,
    );
    let mut usage = UsageTotals::default();
    usage.record_turn(1_200, 400, 0, 300, Some(0.042));
    write_subagent_result_file(
        &events_dir,
        &tid,
        &SubagentResultFile {
            version: SUBAGENT_TASK_VERSION,
            run_id: "bg-failed".to_string(),
            outcome: SubagentOutcome::Failed,
            result: String::new(),
            error: Some("linker failed with exit code 1".to_string()),
            flags: Vec::new(),
            touched: vec!["src/lib.rs".to_string()],
            settled_at: 3_500,
            usage: Some(usage),
        },
    )
    .unwrap();

    state
        .plan_board_ui
        .pending_approvals
        .push(SubagentApprovalRequest {
            request_id: "req-1".to_string(),
            parent_terminal_id: tid.clone(),
            run_id: "bg-live".to_string(),
            command: "rm -rf build/cache".to_string(),
            reason: "Clean stale build artifacts".to_string(),
            created_at: 2_500,
        });

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    rt.update(|s, tx| s.run_command("inspect-subagents", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.subagent_inspector.items.len(), 2);
    // Subagent with pending approval sorts first.
    assert_eq!(
        rt.state.subagent_inspector.items[0].key,
        format!("sub-{tid}-bg-live")
    );

    // Open bg-live Detail and approve inline without leaving the inspector.
    rt.key(KeyEvent::from(Key::Enter));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("subagent-inspector-approval-req-1").is_some());
    assert!(rt.presented("subagent-inspector-approve-req-1").is_some());
    rt.click("subagent-inspector-approve-req-1");
    rt.frame(1.0 / 60.0);
    assert!(rt.state.plan_board_ui.pending_approvals.is_empty());
    assert!(rt.presented("subagent-inspector-approval-req-1").is_none());

    // Switch right to bg-failed Detail: verify status pill, usage summary, copy-error button,
    // and single-card Up/Down scrolling.
    rt.key(KeyEvent::from(Key::Right));
    rt.frame(1.0 / 60.0);
    assert!(rt.presented("subagent-inspector-detail-status").is_some());
    assert!(rt.presented("subagent-inspector-usage").is_some());
    assert!(
        rt.presented("subagent-inspector-copy-subagent-error")
            .is_some()
    );
    assert_eq!(rt.state.subagent_inspector.detail_line_cursor, 0);
    rt.key(KeyEvent::from(Key::Down));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.subagent_inspector.detail_line_cursor, 1);

    // On a finished/inactive subagent, 'f' and End do not arm live follow mode.
    rt.key(KeyEvent::from(Key::Text("f".into())));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.subagent_inspector.detail_follow);
    rt.key(KeyEvent::from(Key::End));
    rt.frame(1.0 / 60.0);
    assert!(!rt.state.subagent_inspector.detail_follow);

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
    let _ = fs::remove_dir_all(&events_dir);
}

#[test]
fn desktop_inspector_enriches_child_sessions_and_suppresses_fake_live_dot_when_idle() {
    let data_dir = temp_dir("insp-badges-data");
    let proj_dir = temp_dir("insp-badges-proj");
    let events_dir = temp_dir("insp-badges-events");
    fs::create_dir_all(&events_dir).unwrap();

    let mut state = AppState::with_data_dir(data_dir.clone());
    state.terminals = selt_terminal::state::TerminalManager::new(Some(events_dir.clone()));
    state.open_project_dir(&proj_dir).unwrap();
    let proj_key = state.active_project_key();

    let parent_tid = state.terminals.seed_demo_tab("Lead Agent", b"lead\r\n");
    let rev_tid = state
        .terminals
        .seed_demo_tab("Codex Reviewer", b"review\r\n");
    let blocked_tid = state.terminals.seed_demo_tab("Worker B", b"blocked\r\n");
    let standby_tid = state
        .terminals
        .seed_demo_tab("Nightly Worker", b"standby\r\n");

    for (tid, kind) in [
        (
            &parent_tid,
            TerminalTabKind::Agent {
                session_id: Some("sess-lead".into()),
                session_file: None,
            },
        ),
        (
            &rev_tid,
            TerminalTabKind::ExternalCli {
                id: "codex".into(),
                label: "Codex".into(),
                program: "codex".into(),
                session_id: Some("sess-rev".into()),
            },
        ),
        (
            &blocked_tid,
            TerminalTabKind::Agent {
                session_id: Some("sess-blk".into()),
                session_file: None,
            },
        ),
        (
            &standby_tid,
            TerminalTabKind::Agent {
                session_id: Some("sess-stby".into()),
                session_file: None,
            },
        ),
    ] {
        if let Some(tab) = state.terminals.tabs.iter_mut().find(|t| t.id == *tid) {
            tab.project_key = proj_key.clone();
            tab.kind = kind;
        }
    }
    if let Some(tab) = state
        .terminals
        .tabs
        .iter_mut()
        .find(|t| t.id == blocked_tid)
    {
        tab.handoff_parent = Some(TerminalHandoffParent {
            terminal_id: parent_tid.clone(),
            session_id: Some("sess-lead".into()),
            notify_on_settle: true,
        });
    }
    let parent_idx = state
        .terminals
        .tabs
        .iter()
        .position(|t| t.id == parent_tid)
        .unwrap();
    state.activate_terminal_tab(parent_idx);

    state.plan_board_ui.tasks.push(PlanTask {
        text: "Audit auth module".to_string(),
        paths: Vec::new(),
        state: PlanTaskState::Review,
        model: None,
        worker_id: None,
        claimed: None,
        candidate: None,
        source: None,
        dispatch_result: None,
        owner_terminal_id: Some(blocked_tid.clone()),
        owner_session_id: None,
        reviewer_terminal_id: Some(rev_tid.clone()),
        reviewer_target: None,
        reviewer_model: None,
        blocked_reason: Some("waiting for API key".to_string()),
        id: Some("T2".to_string()),
        depends_on: Vec::new(),
        invariants: Vec::new(),
        review_round: 2,
    });
    state.plan_board_ui.board_sessions.push(BoardSessionEntry {
        terminal_id: standby_tid.clone(),
        project_key: proj_key.clone(),
        session_id: Some("sess-stby".into()),
        title: "Nightly Worker".to_string(),
        parent_terminal_id: None,
        task_text: None,
        paths: Vec::new(),
        status: BoardSessionStatus::StandBy,
        messageable: true,
        waiting_on_tasks: vec!["T2".to_string()],
    });
    let created = state
        .schedules_ui
        .store
        .create(
            NewScheduledTask {
                title: "Nightly audit".to_string(),
                prompt: "Run security audit".to_string(),
                project_key: proj_key.clone(),
                cwd: proj_dir.to_string_lossy().into_owned(),
                schedule: TaskSchedule::Interval { every_minutes: 60 },
                model: None,
                effort: None,
            },
            10_000,
        )
        .unwrap();
    state
        .schedules_ui
        .store
        .set_last_run_terminal_id(&created.id, standby_tid.clone());

    let mut rt = test_runtime_with(state);
    rt.frame(1.0 / 60.0);

    // Strip appears for child/reviewer, but NO fake live dot renders while all are idle!
    assert!(rt.presented("activity-subagent-strip").is_some());
    assert!(rt.presented("activity-subagent-strip-live-dot").is_none());

    rt.update(|s, tx| s.run_command("inspect-subagents", tx));
    rt.frame(1.0 / 60.0);
    assert_eq!(rt.state.subagent_inspector.items.len(), 3);

    let find_child = |tid: &str| {
        rt.state
            .subagent_inspector
            .items
            .iter()
            .find(|it| it.key == format!("tab-{tid}"))
            .expect("child item present")
            .kind
            .clone()
    };
    match find_child(&rev_tid) {
        InspectorItemKind::ChildSession { review_tasks, .. } => {
            assert_eq!(review_tasks, vec!["Review T2 R2".to_string()]);
        }
        other => panic!("expected reviewer ChildSession, got {other:?}"),
    }
    match find_child(&blocked_tid) {
        InspectorItemKind::ChildSession { blocked_reason, .. } => {
            assert_eq!(blocked_reason.as_deref(), Some("waiting for API key"));
        }
        other => panic!("expected blocked ChildSession, got {other:?}"),
    }
    match find_child(&standby_tid) {
        InspectorItemKind::ChildSession {
            standby,
            waiting_on_tasks,
            scheduled_title,
            ..
        } => {
            assert!(standby);
            assert_eq!(waiting_on_tasks, vec!["T2".to_string()]);
            assert_eq!(scheduled_title.as_deref(), Some("Nightly audit"));
        }
        other => panic!("expected standby/scheduled ChildSession, got {other:?}"),
    }

    // Key-based row click opens the exact clicked reviewer item.
    rt.click(&format!("subagent-inspector-item-tab-{rev_tid}"));
    rt.frame(1.0 / 60.0);
    assert_eq!(
        rt.state.subagent_inspector.mode,
        SubagentInspectorMode::Detail
    );
    assert_eq!(
        rt.state.subagent_inspector.detail_item_key.as_deref(),
        Some(format!("tab-{rev_tid}").as_str())
    );

    let _ = fs::remove_dir_all(&data_dir);
    let _ = fs::remove_dir_all(&proj_dir);
    let _ = fs::remove_dir_all(&events_dir);
}
