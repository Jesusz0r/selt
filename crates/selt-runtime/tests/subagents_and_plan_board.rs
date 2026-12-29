//! Phase 5 Block 5C runtime tests: `SubagentHost` supervisor lifecycle (admission,
//! live claims.json, stdout last-frame SUBAGENT_RESULT parsing, scan_subagent_output flags,
//! cap-4 limit, kill_owner_runs) and `plan_board` task parsing, path extraction,
//! dispatch claim overlap exclusion, settle, finalize, and external task preservation.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use selt_runtime::plan_board::{
    DispatchOutcome, PlanTask, PlanTaskSource, PlanTaskState, ScheduleSpec, dispatch_worker_model,
    finalize_plan_tasks, format_dispatch_briefing, is_review_task, looks_like_path,
    mark_plan_progress, merge_plan_with_external_tasks, parse_plan_model_marker, parse_plan_tasks,
    parse_schedule_marker, pick_dispatch_tasks, settle_dispatch_task,
};
use selt_runtime::subagent_host::{SubagentHost, SubagentHostConfig};
use selt_shared::plan_task::plan_list_present;
use selt_shared::subagent_wire::{
    SUBAGENT_TASK_VERSION, SubagentOutcome, SubagentTaskFile, read_subagent_claims_file,
    read_subagent_decision_file, write_subagent_task_file,
};

static RT_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = RT_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("selt-rt-sub-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_task(
    tid: &str,
    run_id: &str,
    cwd: &Path,
    paths: Vec<&str>,
    created_at: u64,
) -> SubagentTaskFile {
    SubagentTaskFile {
        version: SUBAGENT_TASK_VERSION,
        run_id: run_id.into(),
        task: format!("Work on {run_id}"),
        brief: format!("Brief for {run_id}"),
        resume_run_id: None,
        provider: "anthropic".into(),
        model: "claude-sonnet-5-5".into(),
        protocol: "anthropic-messages".into(),
        effort: "off".into(),
        paths: paths.into_iter().map(ToString::to_string).collect(),
        permission_mode: "ask".into(),
        read_only: false,
        parent_terminal_id: tid.into(),
        cwd: cwd.to_string_lossy().into_owned(),
        depth: 1,
        user_requested: false,
        created_at,
    }
}

#[test]
fn subagent_host_supervises_child_claims_scan_cap_and_kill() {
    let dir = temp_dir("host");
    let proj = dir.join("proj");
    let events = dir.join("events");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&events).unwrap();

    // Mock child binary that prints noise, a control-tag / Human: frame, and handles --subagent-task.
    let mock_bin = dir.join("mock_agent.sh");
    fs::write(
        &mock_bin,
        r#"#!/bin/sh
if [ "$1" != "--subagent-task" ]; then exit 2; fi
case "$2" in
  *bg-1.task.json)
    echo "streaming logs..."
    printf '%s\n' 'SUBAGENT_RESULT {"ok":true,"result":"<system-reminder>x</system-reminder>\nHuman: ok"}'
    ;;
  *)
    sleep 5
    printf '%s\n' 'SUBAGENT_RESULT {"ok":true,"result":"slept"}'
    ;;
esac
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755)).unwrap();
    }

    let host = SubagentHost::new(SubagentHostConfig::new(&mock_bin));

    // Worldline candidates are rejected cleanly and get a failed decision + result.
    let wl_task = make_task("term-wl", "bg-1", &proj, vec![], 100);
    let wl_file = write_subagent_task_file(&events, &wl_task).unwrap();
    assert!(
        host.handle_spawn(
            &events,
            "term-wl",
            "bg-1",
            &wl_file,
            &proj,
            true,
            false,
            BTreeMap::new(),
            None
        )
        .is_err()
    );

    // bg-1 succeeds and scans output flags cleanly.
    let t1 = make_task("term-1", "bg-1", &proj, vec!["src/a.rs"], 101);
    let f1 = write_subagent_task_file(&events, &t1).unwrap();
    host.handle_spawn(
        &events,
        "term-1",
        "bg-1",
        &f1,
        &proj,
        false,
        false,
        BTreeMap::new(),
        None,
    )
    .unwrap();
    assert!(matches!(
        read_subagent_decision_file(&events, "term-1", "bg-1", Some(101)),
        selt_shared::subagent_wire::SubagentDecisionRead::Admitted
    ));
    let res1 = host
        .wait_for_run("term-1", "bg-1", &events, Duration::from_secs(5))
        .expect("bg-1 settled");
    assert_eq!(res1.outcome, SubagentOutcome::Settled);
    assert!(res1.result.contains("&lt;system-reminder&gt;"));
    assert!(res1.flags.contains(&"control-tag".to_string()));
    assert!(res1.flags.contains(&"turn-boundary".to_string()));

    // Spawn 4 sleeping runs (bg-2..bg-5), verify live claims.json, verify 5th spawn (bg-6) succeeds, then kill all.
    for (idx, path) in [
        (2, "src/b.rs"),
        (3, "src/c.rs"),
        (4, "src/d.rs"),
        (5, "src/e.rs"),
    ] {
        let rid = format!("bg-{idx}");
        let t = make_task("term-1", &rid, &proj, vec![path], 200 + idx);
        let tf = write_subagent_task_file(&events, &t).unwrap();
        host.handle_spawn(
            &events,
            "term-1",
            &rid,
            &tf,
            &proj,
            false,
            false,
            BTreeMap::new(),
            None,
        )
        .unwrap();
    }
    assert_eq!(host.active_count(), 4);
    let live_claims = read_subagent_claims_file(&events, "term-1")
        .unwrap()
        .unwrap();
    assert_eq!(live_claims.len(), 4);

    let t6 = make_task("term-1", "bg-6", &proj, vec![], 206);
    let f6 = write_subagent_task_file(&events, &t6).unwrap();
    host.handle_spawn(
        &events,
        "term-1",
        "bg-6",
        &f6,
        &proj,
        false,
        false,
        BTreeMap::new(),
        None,
    )
    .unwrap();
    assert_eq!(host.active_count(), 5);

    assert_eq!(host.kill_owner_runs("term-1", "cleared"), 5);
    for idx in 2..=6 {
        let rid = format!("bg-{idx}");
        let res = host
            .wait_for_run("term-1", &rid, &events, Duration::from_secs(5))
            .expect("killed result");
        assert_eq!(res.outcome, SubagentOutcome::Killed);
    }
    assert_eq!(host.active_count(), 0);
}

#[test]
fn plan_board_parsing_dispatch_selection_and_finalization() {
    let dir = temp_dir("plan");
    let md = concat!(
        "## Plan\n",
        "- [ ] Update `crates/selt-agent/src/lib.rs` (see https://example.com and v0.1.80) @model openai/gpt-6.2-sol\n",
        "- [ ] Refactor `crates/selt-agent/src/lib.rs` exports\n",
        "- [ ] Add @review for `crates/selt-runtime/src/plan_board.rs` @every 15m\n",
        "- [ ] Task without files @at 09:30\n",
    );
    assert!(plan_list_present(md));
    assert!(!looks_like_path("https://example.com"));
    assert!(!looks_like_path("v0.1.80"));
    assert!(!looks_like_path("owner/repo#123"));
    assert!(looks_like_path("crates/selt-agent/src/lib.rs"));

    let mut tasks = parse_plan_tasks(md, Some(&dir));
    assert_eq!(tasks.len(), 4);
    assert_eq!(tasks[0].paths, vec!["crates/selt-agent/src/lib.rs"]);
    assert_eq!(tasks[0].model.as_deref(), Some("openai/gpt-6.2-sol"));
    assert_eq!(dispatch_worker_model(&tasks[0], Some("inherit")), None);
    assert_eq!(
        dispatch_worker_model(&tasks[0], None).as_deref(),
        Some("openai/gpt-6.2-sol")
    );
    assert!(is_review_task(&tasks[2]));
    assert_eq!(
        parse_schedule_marker(&tasks[2].text),
        Some(ScheduleSpec::Every {
            interval_ms: 15 * 60_000
        })
    );
    assert_eq!(
        parse_schedule_marker(&tasks[3].text),
        Some(ScheduleSpec::At {
            hour: 9,
            minute: 30
        })
    );
    assert!(parse_plan_model_marker("run @model /bad").is_none());

    // Scoped dispatch skips task[1] (overlaps task[0]) and task[3] (no files).
    let picked = pick_dispatch_tasks(&tasks, &[], None).unwrap();
    assert_eq!(picked.len(), 2);
    assert_eq!(picked[0].text, tasks[0].text);
    assert_eq!(picked[1].text, tasks[2].text);

    let briefing = format_dispatch_briefing(
        "w-1",
        &picked[0],
        &[
            ("w-1".into(), picked[0].clone()),
            ("w-2".into(), picked[1].clone()),
        ],
    );
    assert!(briefing.contains("### Sibling path claims"));
    assert!(briefing.contains("crates/selt-runtime/src/plan_board.rs"));

    // Progress + settle + verify finalize.
    assert!(mark_plan_progress(
        &mut tasks,
        "crates/selt-agent/src/lib.rs"
    ));
    assert_eq!(tasks[0].state, PlanTaskState::Active);
    let mut outcomes = BTreeMap::from([("crates/selt-agent/src/lib.rs".into(), true)]);
    let settle = settle_dispatch_task(&mut tasks[0], "w-1", &outcomes, true, false);
    assert_eq!(settle, DispatchOutcome::Completed);
    assert!(finalize_plan_tasks(
        &mut tasks,
        &outcomes,
        true,
        Some("w-1")
    ));
    assert_eq!(tasks[0].state, PlanTaskState::Done);

    // GitHub-imported task is preserved across /plan replacements.
    let gh_task = PlanTask {
        text: "Fix #42 in src/gh.rs".into(),
        paths: vec!["src/gh.rs".into()],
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
        id: None,
        depends_on: Vec::new(),
        invariants: Vec::new(),
        review_round: 0,
    };
    let merged = merge_plan_with_external_tasks(vec![tasks[0].clone()], &[gh_task], 50);
    assert_eq!(merged.len(), 2);
    let _ = (&mut outcomes, BTreeSet::<String>::new());
}
