use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use selt_agent::engine::{AgentConfig, AgentEngine, EngineEvent, SubagentRuntimeConfig};
use selt_agent::front_matter::{FrontMatterOpts, build_frozen_system};
use selt_agent::host::admit_host_mutation;
use selt_agent::models::EffortLevel;
use selt_agent::protocol::client::ProviderTransport;
use selt_agent::protocol::wire::{
    ModelResponse, ResponseUsage, StopReason, StreamDelta, TurnRequestParams,
};
use selt_agent::providers::ProviderId;
use selt_agent::session::SessionBundle;
use selt_agent::sidecar::SidecarWriter;
use selt_agent::tui::{TuiApp, TuiSessionConfig, render_frame};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use selt_shared::subagent_wire::{
    SubagentOutcome, SubagentResultFile, commit_subagent_admission, subagent_task_file_name,
    write_subagent_result_file,
};
use serde_json::json;

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("selt-bf-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockTransport {
    responses: Mutex<VecDeque<ModelResponse>>,
    seen_prompts: Mutex<Vec<String>>,
}

impl ProviderTransport for MockTransport {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        _cancel: &AtomicBool,
        _on_event: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        let last = params
            .messages
            .last()
            .map(|m| m.content.to_string())
            .unwrap_or_default();
        self.seen_prompts.lock().unwrap().push(last);
        self.responses
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| "no scripted response".to_string())
    }
}

#[test]
fn admit_host_mutation_enforces_mine_and_preflight_gate() {
    let dir = temp_dir("admit");
    let proj = dir.join("proj");
    let events = dir.join("events");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&events).unwrap();
    let mine_file = proj.join("secret.rs");
    fs::write(&mine_file, "fn secret() {}\n").unwrap();

    let mut protected = BTreeSet::new();
    protected.insert(fs::canonicalize(&mine_file).unwrap());
    let cancel = AtomicBool::new(false);

    // 1. Protected `Mine` path is rejected immediately.
    let err = admit_host_mutation(
        Some(&events),
        Some("term-1"),
        &proj,
        "edit_file",
        "secret.rs",
        &protected,
        &cancel,
    )
    .unwrap_err();
    assert!(err.contains("marked Mine"));

    // 2. Non-protected path with preflight gate waits for host response.
    fs::write(events.join("preflight-gate-term-1.json"), "{}").unwrap();
    let events_bg = events.clone();
    let responder = std::thread::spawn(move || {
        for _ in 0..100 {
            if let Ok(rd) = fs::read_dir(&events_bg) {
                for entry in rd.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if let Some(rest) = name.strip_prefix("preflight-request-term-1-")
                        && let Some(req_id) = rest.strip_suffix(".json")
                    {
                        let resp_path =
                            events_bg.join(format!("preflight-response-term-1-{req_id}.json"));
                        fs::write(
                            resp_path,
                            r#"{"admitted":false,"reason":"blocked by host policy"}"#,
                        )
                        .unwrap();
                        return;
                    }
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });

    let err = admit_host_mutation(
        Some(&events),
        Some("term-1"),
        &proj,
        "write_file",
        "ok.rs",
        &protected,
        &cancel,
    )
    .unwrap_err();
    responder.join().unwrap();
    assert!(err.contains("blocked by host policy"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn engine_fans_in_settled_subagent_results_and_tui_renders_sub_badge() {
    let dir = temp_dir("fanin");
    let proj = dir.join("proj");
    let events = dir.join("events");
    let bundle = dir.join("bundle");
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&events).unwrap();

    // Background mock host admits `bg-1` and writes its settled result file.
    let events_bg = events.clone();
    let expected_task = subagent_task_file_name("term-1", "bg-1").unwrap();
    let host_thread = std::thread::spawn(move || {
        for _ in 0..200 {
            let task_path = events_bg.join(&expected_task);
            if task_path.is_file() {
                let raw = fs::read_to_string(&task_path).unwrap();
                let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
                let created_at = val["createdAt"].as_u64().unwrap_or(0);
                commit_subagent_admission(&events_bg, "term-1", "bg-1", created_at, Ok(()))
                    .unwrap();
                std::thread::sleep(std::time::Duration::from_millis(40));
                write_subagent_result_file(
                    &events_bg,
                    "term-1",
                    &SubagentResultFile {
                        version: 1,
                        run_id: "bg-1".into(),
                        outcome: SubagentOutcome::Settled,
                        result: "Found 2 bugs in parser.rs".into(),
                        error: None,
                        flags: Vec::new(),
                        touched: vec!["src/parser.rs".into()],
                        settled_at: created_at + 50,
                        usage: None,
                    },
                )
                .unwrap();
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    });

    let transport = MockTransport {
        responses: Mutex::new(VecDeque::from([
            // Turn 1: parent spawns background subagent `bg-1`.
            ModelResponse {
                blocks: vec![json!({
                    "type": "tool_use",
                    "id": "call-sub-1",
                    "name": "spawn_subagent",
                    "input": { "task": "Inspect src/parser.rs", "read_only": true }
                })],
                stop_reason: StopReason::ToolUse,
                usage: ResponseUsage::default(),
            },
            // Turn 2: parent tries to finish while `bg-1` is active -> fan-in waits and injects result!
            ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "Waiting for worker." })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            },
            // Turn 3: parent synthesizes the fanned-in `[Subagent results]` turn.
            ModelResponse {
                blocks: vec![json!({
                    "type": "text",
                    "text": "Synthesized: Found 2 bugs in parser.rs"
                })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            },
        ])),
        seen_prompts: Mutex::new(Vec::new()),
    };

    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-5".into(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-fanin".into(),
            session_bundle: SessionBundle::new(&bundle),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Off,
            max_tokens: 1024,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig {
                depth: 0,
                events_dir: Some(events.clone()),
                terminal_id: Some("term-1".into()),
                active_run_id: None,
                admission_timeout_ms: Some(3_000),
                fan_in_timeout_ms: Some(3_000),
            },
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        transport,
    );

    let mut sub_counts = Vec::new();
    let summary = engine
        .run_prompt("Audit parser.rs", None, &mut |ev| {
            if let EngineEvent::SubagentCount(n) = ev {
                sub_counts.push(n);
            }
        })
        .unwrap();
    host_thread.join().unwrap();

    assert_eq!(summary.turns, 3);
    assert!(summary.final_text.contains("Synthesized: Found 2 bugs"));
    assert!(sub_counts.contains(&1));
    assert_eq!(sub_counts.last(), Some(&0));

    // Verify TUI renders `[2 sub]` badge in status bar.
    let frozen = build_frozen_system(&FrontMatterOpts {
        cwd: proj.clone(),
        user_agents_path: None,
        user_skill_dir: None,
        date_override: None,
        include_probes: false,
        memory_root: None,
        project_key: None,
    });
    let mut app = TuiApp::new(TuiSessionConfig {
        provider: Some(ProviderId::Anthropic),
        model: "claude-sonnet-4-5".into(),
        cwd: proj,
        effort: EffortLevel::Off,
        context_window: 200_000,
        permission_mode: AgentPermissionMode::Ask,
        plan_mode: false,
        diagnostics: frozen.diagnostics,
        skills: Vec::new(),
    });
    app.apply_engine_event(&EngineEvent::SubagentCount(2));
    let frame = render_frame(&app, 120, 20);
    assert!(frame.contains("2 sub"));

    let _ = fs::remove_dir_all(&dir);
}
