//! Loopback HTTP SSE end-to-end tests + tools, permissions, retry, and projection tests.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};

use selt_agent::catalog::CatalogRouteHints;
use selt_agent::engine::{AgentConfig, AgentEngine, EngineEvent, SubagentRuntimeConfig};
use selt_agent::models::EffortLevel;
use selt_agent::permissions::{PermissionDecision, evaluate_bash_permission};
use selt_agent::projection::{
    AnchoredOverlay, DEFAULT_OVERLAY_BYTES, build_request_overlay, project_request_messages,
};
use selt_agent::protocol::client::UreqProviderClient;
use selt_agent::providers::ProviderId;
use selt_agent::quiet_wins::NO_QUIET_WINS_CLASS;
use selt_agent::retry::{jitter_retry_delay_ms, retry_after_ms};
use selt_agent::session::{MessageRole, ReplayContent, ReplayMessage, SessionBundle};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::tools::{ToolContext, execute_builtin_tool};

static E2E_SEQ: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let id = E2E_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "selt-agent-e2e-{label}-{}-{id}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn spawn_mock_sse_server(
    responses: Vec<String>,
) -> (String, Arc<Mutex<Vec<Value>>>, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_ref = Arc::clone(&captured);

    let handle = thread::spawn(move || {
        for sse_body in responses {
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut stream = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(
                            Instant::now() < deadline,
                            "mock SSE server timed out waiting for client turn"
                        );
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept client failed: {e}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut content_len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line == "\n" || line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            reader.read_exact(&mut body_buf).unwrap();
            let parsed: Value = serde_json::from_slice(&body_buf).unwrap_or(Value::Null);
            captured_ref.lock().unwrap().push(parsed);

            let http = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                sse_body.len(),
                sse_body
            );
            stream.write_all(http.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });
    (
        format!("http://127.0.0.1:{}", addr.port()),
        captured,
        handle,
    )
}

#[test]
fn anthropic_messages_sse_e2e_verifies_edit_bash_sidecar_prefix_and_replay() {
    let dir = TempDir::new("anthropic-e2e");
    let proj = dir.path().join("proj");
    let events_dir = dir.path().join("events");
    let bundle_dir = dir.path().join("session");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/lib.rs"), "pub fn val() -> i32 { 1 }\n").unwrap();

    let sse_turn_1 = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1000,\"cache_read_input_tokens\":800}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"Inspecting.\"}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_edit_1\",\"name\":\"edit\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src/lib.rs\\\",\\\"old_text\\\":\\\"1\\\",\\\"new_text\\\":\\\"42\\\"}\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":45}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let sse_turn_2 = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1200,\"cache_read_input_tokens\":1000}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_bash_2\",\"name\":\"bash\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\\\"echo check-ok\\\"}\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":25}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let sse_turn_3 = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1300,\"cache_read_input_tokens\":1200}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Updated to 42 and verified.\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":20}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let (base_url, captured, server) =
        spawn_mock_sse_server(vec![sse_turn_1, sse_turn_2, sse_turn_3]);
    let headers = BTreeMap::from([("x-api-key".into(), "test-key".into())]);
    let client = UreqProviderClient::new(ProviderId::Anthropic, base_url, headers);
    let sidecar = SidecarWriter::new(Some(events_dir.clone()), Some("term-1".into()), 2);

    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5".to_string(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-anthropic".to_string(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar,
            effort: EffortLevel::Medium,
            max_tokens: 4096,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        client,
    );

    let mut events = Vec::new();
    let summary = engine
        .run_prompt("Change 1 to 42", Some("open: src/lib.rs"), &mut |ev| {
            events.push(ev);
        })
        .unwrap();
    server.join().unwrap();

    assert_eq!(summary.status, "success");
    assert_eq!(summary.critical_class, None);
    assert_eq!(summary.turns, 3);
    assert_eq!(summary.final_text, "Updated to 42 and verified.");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EngineEvent::ThinkingDelta(t) if t.contains("Inspecting")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EngineEvent::ToolStart { name, .. } if name == "edit"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EngineEvent::ToolEnd { name, ok: true, .. } if name == "bash"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, EngineEvent::Meter(m) if m.contains("[meter]")))
    );
    assert!(
        fs::read_to_string(proj.join("src/lib.rs"))
            .unwrap()
            .contains("42")
    );

    // Verify all 3 Anthropic requests had cache_control and byte-identical Zone 1 system/tools.
    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0]["system"], reqs[1]["system"]);
    assert_eq!(reqs[1]["system"], reqs[2]["system"]);
    assert_eq!(reqs[0]["tools"], reqs[1]["tools"]);
    assert_eq!(
        reqs[0]["system"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );

    // Verify sidecar JSONL emitted agent_start -> tool_start/tool_end(entryId) -> agent_settled.
    let sidecar_text = fs::read_to_string(events_dir.join("term-1.jsonl")).unwrap();
    let sidecar_lines: Vec<Value> = sidecar_text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(sidecar_lines.first().unwrap()["type"], "agent_start");
    assert_eq!(sidecar_lines.last().unwrap()["type"], "agent_settled");
    assert_eq!(sidecar_lines.last().unwrap()["outcome"], "success");
    let edit_end = sidecar_lines
        .iter()
        .find(|v| v["type"] == "tool_end" && v["name"] == "edit")
        .unwrap();
    let entry_id = edit_end["entryId"].as_u64().unwrap();
    let replayed = SessionBundle::new(&bundle_dir)
        .replay(Some(entry_id))
        .unwrap();
    assert!(replayed.messages.iter().any(|m| m.sseq == entry_id));
}

#[test]
fn openai_responses_e2e_triggers_no_quiet_wins_without_bash_check() {
    let dir = TempDir::new("openai-nqw");
    let proj = dir.path().join("proj");
    let bundle_dir = dir.path().join("session");
    fs::create_dir_all(&proj).unwrap();

    let sse_turn_1 = concat!(
        "data: {\"type\":\"response.output_item.added\",\"item\":{\"type\":\"function_call\",\"call_id\":\"fc_1\",\"name\":\"write_file\"}}\n\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"call_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\\\"note.txt\\\",\\\"content\\\":\\\"hi\\\"}\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":500,\"output_tokens\":20,\"input_tokens_details\":{\"cached_tokens\":0}}}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let sse_turn_2 = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Done writing note.txt.\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":600,\"output_tokens\":10,\"input_tokens_details\":{\"cached_tokens\":400}}}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let (base_url, captured, server) =
        spawn_mock_sse_server(vec![sse_turn_1, sse_turn_2.clone(), sse_turn_2]);
    let client = UreqProviderClient::new(ProviderId::OpenAi, base_url, BTreeMap::new());
    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::OpenAi,
            model: "gpt-5.6-sol".to_string(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-openai-1".to_string(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 4096,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        client,
    );

    let summary = engine
        .run_prompt("Write note.txt", None, &mut |_| {})
        .unwrap();
    server.join().unwrap();

    // Edited a file without running any bash verification -> fail-closed No Quiet Wins!
    assert_eq!(summary.status, "failure");
    assert_eq!(summary.critical_class.as_deref(), Some(NO_QUIET_WINS_CLASS));
    assert_eq!(summary.turns, 3);
    assert!(proj.join("note.txt").exists());

    let reqs = captured.lock().unwrap();
    assert_eq!(
        reqs.len(),
        3,
        "expected 1 bounded no-quiet-wins recovery turn"
    );
    let turn3_input = reqs[2]["input"].to_string();
    assert!(
        turn3_input.contains("[Recovery]"),
        "recovery turn should carry request-only [Recovery] nudge"
    );
    assert!(
        !turn3_input.contains("Done writing note.txt."),
        "recovery turn must exclude discarded premature assistant reply"
    );
    let replayed = SessionBundle::new(&bundle_dir).replay(None).unwrap();
    for msg in &replayed.messages {
        assert!(
            !format!("{:?}", msg.content).contains("[Recovery]"),
            "request-only [Recovery] nudge must not be persisted on exhausted failure"
        );
    }
    assert_eq!(reqs[0]["input"][0]["role"], "developer");
    assert_eq!(reqs[0]["store"], false);
    assert_eq!(reqs[0]["include"], json!(["reasoning.encrypted_content"]));
    // Custom/loopback OpenAI base URL does not claim direct api.openai.com cache policy.
    assert!(reqs[0].get("prompt_cache_key").is_none());
}

#[test]
fn tools_permissions_retry_and_anchored_projection_work_cleanly() {
    let dir = TempDir::new("tools-perms");
    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(
        proj.join("src/a.rs"),
        "pub fn alpha() {}\npub fn beta() {}\n",
    )
    .unwrap();

    let ctx = ToolContext {
        cwd: proj.clone(),
        allow_paths: BTreeSet::new(),
        protected_paths: BTreeSet::new(),
        skills: Vec::new(),
        permission_mode: AgentPermissionMode::Dangerous,
        permission_rules: ProjectPermissionRules {
            bash_allow: vec!["cargo test".to_string()],
            ..Default::default()
        },
        cancel: Arc::new(AtomicBool::new(false)),
        approve_bash: None,
        subagent_claims_ctx: None,
        sessions_root: None,
        current_session_id: None,
        provider: None,
        worldline_candidate: false,
        project_key: None,
        memory_root: None,
    };

    assert!(!execute_builtin_tool(&ctx, "read_file", &json!({ "path": "src/a.rs" })).is_error);
    assert!(execute_builtin_tool(&ctx, "read_file", &json!({ "path": "../outside" })).is_error);
    assert!(
        execute_builtin_tool(&ctx, "grep", &json!({ "pattern": "alpha" }))
            .content
            .contains("src/a.rs:1")
    );
    assert_eq!(
        execute_builtin_tool(&ctx, "glob", &json!({ "pattern": "src/*.rs" })).content,
        "src/a.rs"
    );
    let brace_glob = execute_builtin_tool(&ctx, "glob", &json!({ "pattern": "src/{a,b}.rs" }));
    assert!(!brace_glob.is_error, "{}", brace_glob.content);
    assert_eq!(brace_glob.content, "src/a.rs");
    assert!(execute_builtin_tool(&ctx, "glob", &json!({ "pattern": "src/[ab].rs" })).is_error);
    assert!(execute_builtin_tool(&ctx, "glob", &json!({ "pattern": "src/{..,a}/x" })).is_error);

    // Timeout enforcement kills sleeping process group cleanly.
    let bash_timeout = execute_builtin_tool(
        &ctx,
        "bash",
        &json!({ "command": "sleep 5", "timeout_s": 1 }),
    );
    assert!(bash_timeout.is_error);
    assert!(bash_timeout.content.contains("timed out"));

    // Permission rules: dangerous blocks `rm -rf`, allows `echo ok` and `cargo test -p selt-agent`.
    assert!(matches!(
        evaluate_bash_permission(
            AgentPermissionMode::Dangerous,
            &ctx.permission_rules,
            "rm -rf /tmp/x"
        ),
        PermissionDecision::Prompt(_)
    ));
    assert_eq!(
        evaluate_bash_permission(
            AgentPermissionMode::Ask,
            &ctx.permission_rules,
            "cargo test -p selt-agent"
        ),
        PermissionDecision::Allow
    );

    // Retry-After + x-should-retry handling.
    let mut h = BTreeMap::new();
    h.insert("Retry-After".into(), "4".into());
    assert_eq!(retry_after_ms(429, &h, 0), Some(4_000));
    h.insert("X-Should-Retry".into(), "false".into());
    assert_eq!(retry_after_ms(429, &h, 0), None);
    assert_eq!(jitter_retry_delay_ms(1_000, 1.0), 750);

    // Anchored <working-set> projection leaves earlier prefix identical when newer prompt overlay changes.
    let ov1 = build_request_overlay("open: a.rs", DEFAULT_OVERLAY_BYTES).unwrap();
    let ov2 = build_request_overlay("open: b.rs", DEFAULT_OVERLAY_BYTES).unwrap();
    let msgs = vec![
        ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text("p1".into()),
            sseq: 1,
            tokens: None,
        },
        ReplayMessage {
            role: MessageRole::Assistant,
            content: ReplayContent::Text("r1".into()),
            sseq: 2,
            tokens: None,
        },
        ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text("p2".into()),
            sseq: 3,
            tokens: None,
        },
    ];
    let p_a = project_request_messages(
        &msgs[..2],
        &[AnchoredOverlay {
            before_sseq: 1,
            overlay: ov1.clone(),
        }],
    );
    let p_b = project_request_messages(
        &msgs,
        &[
            AnchoredOverlay {
                before_sseq: 1,
                overlay: ov1,
            },
            AnchoredOverlay {
                before_sseq: 3,
                overlay: ov2,
            },
        ],
    );
    assert_eq!(p_a.messages, p_b.messages[..p_a.messages.len()]);
}

#[test]
fn sse_trailing_comma_repair_max_tokens_refusal_and_utf8_overlay_bounds() {
    let dir = TempDir::new("sse-edge");
    let proj = dir.path().join("proj");
    let bundle_dir = dir.path().join("session");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::write(proj.join("src/a.rs"), "pub fn item() {}\n").unwrap();

    // Turn 1: SSE trailing comma JSON in non-truncated turn -> repaired and executed.
    let sse_turn_1 = concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c1\",\"name\":\"read_file\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src/a.rs\\\",}\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":10}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    // Turn 2: max_tokens truncated turn carrying a malformed write_file -> refused without touching disk.
    let sse_turn_2 = concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"c2\",\"name\":\"write_file\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\\\"src/new.rs\\\",\\\"content\\\":\\\"broken\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":20}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    // Turn 3: Final text response.
    let sse_turn_3 = concat!(
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"Recovered cleanly.\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "data: [DONE]\n\n"
    ).to_string();

    let (base_url, _captured, server) =
        spawn_mock_sse_server(vec![sse_turn_1, sse_turn_2, sse_turn_3]);
    let client = UreqProviderClient::new(ProviderId::Anthropic, base_url, BTreeMap::new());
    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5".to_string(),
            cwd: proj.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-edge".to_string(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 4096,
            context_window: None,
            catalog_hints: Default::default(),
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: false,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        client,
    );

    let summary = engine.run_prompt("Check a.rs", None, &mut |_| {}).unwrap();
    server.join().unwrap();
    assert_eq!(summary.status, "success");
    assert_eq!(summary.final_text, "Recovered cleanly.");
    assert!(!proj.join("src/new.rs").exists());

    // Multibyte UTF-8 truncation boundary in build_request_overlay never panics.
    let multibyte = "áéíóú".repeat(20);
    let exact_len = format!("<working-set>\n{multibyte}\n</working-set>").len();
    assert!(build_request_overlay(&multibyte, exact_len).is_some());
    let truncated = build_request_overlay(&multibyte, 72).unwrap();
    assert!(truncated.bytes <= 72);
    assert!(truncated.text.contains("<!-- host context omitted -->"));
}

#[test]
fn opencode_go_catalog_hints_override_protocol_and_clamp_effort() {
    let tmp = TempDir::new("catalog-hints");
    let proj = tmp.path.join("proj");
    let bundle_dir = tmp.path.join("bundle");
    fs::create_dir_all(&proj).unwrap();

    // OpenAI Chat Completions SSE chunk + usage.
    let sse = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Routed via completions.\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":4,\"prompt_tokens_details\":{\"cached_tokens\":80}}}\n\n",
        "data: [DONE]\n\n"
    )
    .to_string();

    let (base_url, captured, server) = spawn_mock_sse_server(vec![sse]);
    let client = UreqProviderClient::new(ProviderId::OpenCodeGo, base_url, BTreeMap::new());
    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::OpenCodeGo,
            // Without catalog hints, `minimax-*` falls back to AnthropicMessages (`/messages`).
            model: "minimax-m4".to_string(),
            cwd: proj,
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-hints".to_string(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: Some(1_000_000),
            catalog_hints: CatalogRouteHints {
                supported_endpoints: vec!["/chat/completions".to_string()],
                effort_levels: vec![EffortLevel::Low, EffortLevel::High, EffortLevel::Max],
                protocol_override: None,
            },
            permission_mode: AgentPermissionMode::Always,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: false,
            read_only: true,
            worldline_candidate: false,
            mcp_config_path: None,
            mcp_auth_path: None,
            allow_loopback_mcp: false,
            subagent: SubagentRuntimeConfig::default(),
            approve_bash: None,
            cancel: Arc::new(AtomicBool::new(false)),
        },
        client,
    );

    let summary = engine.run_prompt("Hello", None, &mut |_| {}).unwrap();
    server.join().unwrap();
    assert_eq!(summary.status, "success");
    assert_eq!(summary.final_text, "Routed via completions.");

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0]["model"], "minimax-m4");
    assert!(reqs[0].get("system").is_none());
    assert_eq!(reqs[0]["messages"][0]["role"], "system");
    assert_eq!(reqs[0]["reasoning_effort"], "high");
}
