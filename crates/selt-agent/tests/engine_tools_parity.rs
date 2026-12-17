//! Bloque R3 regression suite: compaction/reclaim/projection/session 1:1 parity,
//! tail-capturing bash, atomic/fuzzy/CRLF edit + claim/mine guards, quote-aware
//! permissions, host adapter, mid-turn overflow recovery, and steering drain.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use selt_agent::compaction::{
    FileInventory, PROTECT_TURNS, build_handoff_message, compact_cost_token_threshold,
    is_context_overflow_message, is_handoff_message, should_compact_for_cache_cost_ext,
};
use selt_agent::engine::{AgentConfig, AgentEngine, SubagentRuntimeConfig};
use selt_agent::host::{
    consume_startup_control, read_context_files, read_protected_paths, structured_startup_text,
};
use selt_agent::models::EffortLevel;
use selt_agent::permissions::{
    BashSafety, PermissionDecision, bash_command_prefix, classify_bash_command,
    evaluate_bash_permission, is_sensitive_path,
};
use selt_agent::projection::{
    DEFAULT_OVERLAY_BYTES, RequestOverlays, WireMessage, project_request_messages,
    validate_tool_sequences,
};
use selt_agent::protocol::client::ProviderTransport;
use selt_agent::protocol::wire::{
    ModelResponse, ResponseUsage, StopReason, StreamDelta, TurnRequestParams,
};
use selt_agent::providers::ProviderId;
use selt_agent::reclaim::{PruneCooldown, ReclaimPlanOptions, plan_reclamation};
use selt_agent::session::{
    MessageRole, ReplayContent, ReplayMessage, SessionBundle, SessionRevisionKind,
    StoredSessionRecord,
};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::tools::fs_edit::apply_atomic_edits;
use selt_agent::tools::{ToolContext, execute_builtin_tool};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use selt_shared::subagent_wire::{SubagentClaimSet, write_subagent_claims_file};
use serde_json::json;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        let ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let p = std::env::temp_dir().join(format!("selt-r3-{tag}-{}-{ns}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn reclaim_walks_oldest_first_enforces_cooldown_and_compaction_thresholds_match_v0180() {
    let mut msgs = Vec::new();
    for turn in 0..4u64 {
        let sseq_u = turn * 2 + 1;
        let sseq_a = turn * 2 + 2;
        msgs.push(ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text(format!("Prompt {turn}")),
            sseq: sseq_u,
            tokens: None,
        });
        // Turns 0 and 1 (sseq 2 and 4) both have large tool results behind PROTECT_TURNS.
        let body = if turn < 2 {
            "X".repeat(3_200)
        } else {
            "small".to_string()
        };
        msgs.push(ReplayMessage {
            role: MessageRole::Assistant,
            content: ReplayContent::Blocks(vec![
                json!({ "type": "tool_use", "id": format!("c{turn}"), "name": "read_file", "input": { "path": format!("f{turn}.rs") } }),
                json!({ "type": "tool_result", "tool_use_id": format!("c{turn}"), "content": body }),
            ]),
            sseq: sseq_a,
            tokens: None,
        });
    }

    // Reclaim enough for only 1 block: must pick sseq 2 (oldest) first, NOT sseq 4!
    let picks = plan_reclamation(
        &msgs,
        &ReclaimPlanOptions {
            system_tokens: 0,
            tool_schema_tokens: 0,
            usable_window: 2_700,
            protect_turns: PROTECT_TURNS,
            billed_tokens: None,
        },
    );
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].target.sseq, 2);

    // Cooldown holds for 2 turns unless fill hits >= 92% critical threshold.
    let mut cd = PruneCooldown::default();
    cd.record_prune(3);
    assert!(cd.holds(4, 82_000, 100_000));
    assert!(!cd.holds(4, 95_000, 100_000));
    assert!(!cd.holds(5, 82_000, 100_000));

    // Compaction thresholds & helpers.
    assert_eq!(compact_cost_token_threshold(None), 100_000);
    assert!(!should_compact_for_cache_cost_ext(
        Some(150_000),
        Some(0.1),
        None,
        true
    ));
    assert!(should_compact_for_cache_cost_ext(
        Some(150_000),
        Some(0.1),
        None,
        false
    ));
    assert!(is_context_overflow_message(
        "HTTP 400: prompt is too long: 210000 tokens > 200000 maximum"
    ));

    let handoff = build_handoff_message(
        "summary text",
        &FileInventory {
            files_read: vec!["src/a.rs".into()],
            files_modified: vec!["src/b.rs".into()],
        },
        7,
    );
    assert!(is_handoff_message(&handoff));
    let ReplayContent::Text(ref t) = handoff.content else {
        panic!("expected handoff text");
    };
    assert!(t.starts_with("<context-handoff>"));
    assert!(t.contains("<file-inventory>"));
}

#[test]
fn projection_dedups_overlays_downgrades_unsigned_thinking_and_validates_tool_pairs() {
    let mut overlays = RequestOverlays::default();
    overlays.capture(1, Some("open: a.rs"), DEFAULT_OVERLAY_BYTES);
    overlays.capture(3, Some("open: a.rs"), DEFAULT_OVERLAY_BYTES); // identical -> deduped
    overlays.capture(5, None, DEFAULT_OVERLAY_BYTES); // cleared after non-empty -> notice
    overlays.capture(7, None, DEFAULT_OVERLAY_BYTES); // duplicate notice -> deduped
    assert_eq!(overlays.entries().len(), 2);
    assert_eq!(overlays.entries()[0].before_sseq, 1);
    assert_eq!(overlays.entries()[1].before_sseq, 5);
    assert!(
        overlays.entries()[1]
            .overlay
            .text
            .contains("No current host context.")
    );

    let msgs = vec![
        ReplayMessage {
            role: MessageRole::User,
            content: ReplayContent::Text("hi".into()),
            sseq: 1,
            tokens: None,
        },
        ReplayMessage {
            role: MessageRole::Assistant,
            content: ReplayContent::Blocks(vec![
                json!({ "type": "thinking", "thinking": "unsigned thought" }),
                json!({ "type": "thinking", "thinking": "signed thought", "signature": "sig_ok" }),
                json!({ "type": "tool_use", "id": "t1", "name": "read_file", "input": {} }),
            ]),
            sseq: 2,
            tokens: None,
        },
    ];
    let proj = project_request_messages(&msgs, overlays.entries());
    // Plain-string overlay content precedes sseq 1.
    assert!(proj.messages[0].content.is_string());
    let asst_blocks = proj.messages[2].content.as_array().unwrap();
    assert_eq!(asst_blocks[0]["type"], "text");
    assert_eq!(asst_blocks[0]["text"], "unsigned thought");
    assert_eq!(asst_blocks[1]["type"], "thinking");
    assert_eq!(asst_blocks[1]["signature"], "sig_ok");

    let cleaned = validate_tool_sequences(vec![
        WireMessage {
            role: MessageRole::Assistant,
            content: json!([{ "type": "tool_use", "id": "t1", "name": "read_file", "input": {} }]),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!([
                { "type": "tool_result", "tool_use_id": "t1", "content": "ok" },
                { "type": "tool_result", "tool_use_id": "t1", "content": "dup" },
                { "type": "tool_result", "tool_use_id": "orphan", "content": "bad" }
            ]),
        },
    ]);
    let user_blocks = cleaned[1].content.as_array().unwrap();
    assert_eq!(user_blocks.len(), 1);
    assert_eq!(user_blocks[0]["content"], "ok");
}

#[test]
fn session_replay_stamps_handoff_sseq_and_recovers_stubbed_block() {
    let dir = TempDir::new("sess-recover");
    let bundle = SessionBundle::new(dir.path().join("bundle"));
    let orig_block = json!({
        "type": "tool_result",
        "tool_use_id": "c1",
        "content": "original-payload-bytes"
    });
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![orig_block.clone()]),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Revision {
            storage_seq: 2,
            revision: SessionRevisionKind::Summarize {
                evicted: 1,
                message: ReplayMessage {
                    role: MessageRole::User,
                    content: ReplayContent::Text(
                        "<context-handoff>\ndone\n</context-handoff>".into(),
                    ),
                    sseq: 0,
                    tokens: None,
                },
            },
        })
        .unwrap();

    let replayed = bundle.replay(None).unwrap();
    assert_eq!(replayed.messages.len(), 1);
    assert_eq!(replayed.messages[0].sseq, 2);
    assert_eq!(bundle.recover_session_block(1, 0).unwrap(), orig_block);
}

#[test]
fn bash_captures_tail_and_separates_stderr() {
    let dir = TempDir::new("bash-tail");
    let ctx = ToolContext {
        cwd: dir.path().to_path_buf(),
        allow_paths: BTreeSet::new(),
        protected_paths: BTreeSet::new(),
        skills: Vec::new(),
        permission_mode: AgentPermissionMode::Always,
        permission_rules: ProjectPermissionRules::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        approve_bash: None,
        subagent_claims_ctx: None,
    };
    let res = execute_builtin_tool(
        &ctx,
        "bash",
        &json!({
            "command": "python3 -c 'print(\"A\" * 35000); print(\"FINAL_TAIL_MARKER\")' && echo 'ERR_LINE' >&2"
        }),
    );
    assert!(!res.is_error, "bash failed: {}", res.content);
    assert!(
        res.content.contains("FINAL_TAIL_MARKER"),
        "expected tail marker in output, got: {}",
        &res.content[..res.content.len().min(300)]
    );
    assert!(res.content.contains("[stderr]\nERR_LINE"));
}

#[test]
fn fs_edit_enforces_claims_mine_crlf_fuzzy_atomic_batch_and_read_contract() {
    let dir = TempDir::new("fs-edit");
    let proj = dir.path().join("proj");
    let events = dir.path().join("events");
    fs::create_dir_all(proj.join("src")).unwrap();
    fs::create_dir_all(&events).unwrap();

    let crlf_path = proj.join("src/crlf.rs");
    fs::write(&crlf_path, "fn main() {\r\n    let x = 1;\r\n}\r\n").unwrap();
    let mine_path = proj.join("src/protected.rs");
    fs::write(&mine_path, "const SECRET: i32 = 1;\n").unwrap();
    let locked_path = proj.join("src/locked.rs");
    fs::write(&locked_path, "pub fn locked() {}\n").unwrap();

    // Sibling subagent claim blocks `edit` too (not just `write_file`).
    assert!(write_subagent_claims_file(
        &events,
        "term-1",
        &[SubagentClaimSet {
            run_id: "bg-1".into(),
            paths: vec!["src/locked.rs".into()],
        }],
    ));
    // Host `mine-<tid>.json` blocks edits/writes.
    fs::write(
        events.join("mine-term-1.json"),
        serde_json::to_string(&vec![mine_path.display().to_string()]).unwrap(),
    )
    .unwrap();
    let protected = read_protected_paths(&events, "term-1");

    let ctx = ToolContext {
        cwd: proj.clone(),
        allow_paths: BTreeSet::new(),
        protected_paths: protected,
        skills: Vec::new(),
        permission_mode: AgentPermissionMode::Always,
        permission_rules: ProjectPermissionRules::default(),
        cancel: Arc::new(AtomicBool::new(false)),
        approve_bash: None,
        subagent_claims_ctx: Some((events.clone(), "term-1".into(), Some("bg-2".into()))),
    };

    let denied_claim = execute_builtin_tool(
        &ctx,
        "edit",
        &json!({ "path": "src/locked.rs", "old_text": "locked", "new_text": "hacked" }),
    );
    assert!(denied_claim.is_error);
    assert!(denied_claim.content.contains("sibling subagent claim"));

    let denied_mine = execute_builtin_tool(
        &ctx,
        "edit",
        &json!({ "path": "src/protected.rs", "old_text": "1", "new_text": "2" }),
    );
    assert!(denied_mine.is_error);
    assert!(denied_mine.content.contains("host-protected"));

    // CRLF preservation + fuzzy indent match.
    let ok_edit = execute_builtin_tool(
        &ctx,
        "edit",
        &json!({ "path": "src/crlf.rs", "old_text": "let x = 1;", "new_text": "    let x = 2;" }),
    );
    assert!(!ok_edit.is_error, "{}", ok_edit.content);
    let updated_raw = fs::read_to_string(&crlf_path).unwrap();
    assert!(updated_raw.contains("let x = 2;\r\n"));

    // Overlapping batch edits fail atomically.
    let overlap = apply_atomic_edits(
        "alpha beta gamma",
        &[("alpha beta", "X", false), ("beta gamma", "Y", false)],
    );
    assert!(overlap.unwrap_err().contains("overlapping edits"));

    // Near-miss diagnostic points to closest line.
    let miss = execute_builtin_tool(
        &ctx,
        "edit",
        &json!({ "path": "src/crlf.rs", "old_text": "let x = 999;", "new_text": "let x = 3;" }),
    );
    assert!(miss.is_error);
    assert!(miss.content.contains("nearest line 2"));

    // read_file rejects combining offset + start_line, and line-range emits verbatim header.
    let bad_combo = execute_builtin_tool(
        &ctx,
        "read_file",
        &json!({ "path": "src/crlf.rs", "start_line": 1, "offset": 0 }),
    );
    assert!(bad_combo.is_error);
    let range = execute_builtin_tool(
        &ctx,
        "read_file",
        &json!({ "path": "src/crlf.rs", "start_line": 1, "end_line": 2 }),
    );
    assert!(!range.is_error);
    assert!(
        range
            .content
            .starts_with("src/crlf.rs lines 1-2\nfn main() {")
    );
}

#[test]
fn quote_aware_permissions_and_host_context_and_startup_control_work() {
    // Quoted `;` and `|` must NOT falsely split or reject allow-prefix rules.
    assert_eq!(
        classify_bash_command(r#"echo "hello; world | ok""#),
        BashSafety::Safe
    );
    assert_eq!(
        bash_command_prefix(r#"cargo test --offline -p selt-agent"#).as_deref(),
        Some("cargo test")
    );
    let rules = ProjectPermissionRules {
        bash_allow: vec!["echo".into()],
        ..Default::default()
    };
    assert_eq!(
        evaluate_bash_permission(AgentPermissionMode::Ask, &rules, r#"echo "a; b | c""#),
        PermissionDecision::Allow
    );
    assert!(matches!(
        classify_bash_command("python3 -c 'import os'"),
        BashSafety::Dangerous(_)
    ));
    assert!(matches!(
        classify_bash_command("sh -c 'echo hi'"),
        BashSafety::Dangerous(_)
    ));
    assert!(is_sensitive_path(".gitmodules"));
    assert!(is_sensitive_path(".husky/pre-commit"));

    // Host adapter: context files + startup-control consume.
    let dir = TempDir::new("host-adapter");
    fs::write(dir.path().join("verify-t1.txt"), "tests failed in foo.rs").unwrap();
    fs::write(dir.path().join("edits-t1.md"), "modified src/lib.rs").unwrap();
    let ctx = read_context_files(dir.path(), "t1");
    assert!(
        ctx.text
            .contains("<verify>\ntests failed in foo.rs\n</verify>")
    );
    assert!(ctx.text.contains("<edits>\nmodified src/lib.rs\n</edits>"));
    assert_eq!(ctx.digests.len(), 5);

    fs::write(
        dir.path().join("startup-control-t1.json"),
        r#"{"action":"prompt","content":[{"type":"text","text":"resume plan"}]}"#,
    )
    .unwrap();
    let ctrl = consume_startup_control(dir.path(), "t1", "bridge-1").unwrap();
    assert_eq!(ctrl.action, "prompt");
    assert_eq!(structured_startup_text(&ctrl), "resume plan");
    assert!(consume_startup_control(dir.path(), "t1", "bridge-1").is_none());
}

struct OverflowAndSteerTransport {
    outcomes: Mutex<VecDeque<Result<ModelResponse, String>>>,
    seen_turns: Mutex<Vec<usize>>,
}

impl ProviderTransport for OverflowAndSteerTransport {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        _cancel: &AtomicBool,
        _on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        self.seen_turns.lock().unwrap().push(params.messages.len());
        self.outcomes.lock().unwrap().pop_front().unwrap()
    }
}

#[test]
fn engine_recovers_from_mid_turn_context_overflow_and_drains_steering() {
    let dir = TempDir::new("engine-overflow");
    let proj = dir.path().join("proj");
    let bundle_dir = dir.path().join("sess");
    fs::create_dir_all(&proj).unwrap();

    // Seed durable session with an earlier oversized tool_result so overflow recovery can stub it.
    let bundle = SessionBundle::new(&bundle_dir);
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 1,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Text("old prompt".into()),
                sseq: 1,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 2,
            message: ReplayMessage {
                role: MessageRole::Assistant,
                content: ReplayContent::Blocks(vec![
                    json!({ "type": "tool_use", "id": "old_1", "name": "read_file", "input": { "path": "big.txt" } }),
                ]),
                sseq: 2,
                tokens: None,
            },
        })
        .unwrap();
    bundle
        .append_record(&StoredSessionRecord::Message {
            storage_seq: 3,
            message: ReplayMessage {
                role: MessageRole::User,
                content: ReplayContent::Blocks(vec![
                    json!({ "type": "tool_result", "tool_use_id": "old_1", "content": "Z".repeat(8_000) }),
                ]),
                sseq: 3,
                tokens: None,
            },
        })
        .unwrap();

    let transport = OverflowAndSteerTransport {
        outcomes: Mutex::new(VecDeque::from([
            Err("provider anthropic HTTP 400: prompt is too long".to_string()),
            Ok(ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "Recovered cleanly." })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage {
                    uncached_input_tokens: Some(120),
                    output_tokens: 15,
                    ..Default::default()
                },
            }),
        ])),
        seen_turns: Mutex::new(Vec::new()),
    };

    let mut engine = test_engine(proj, bundle, transport);
    engine.replay_existing().unwrap();
    let summary = engine.run_prompt("continue", None, &mut |_| {}).unwrap();
    assert_eq!(summary.status, "success");
    assert_eq!(summary.final_text, "Recovered cleanly.");
}

#[test]
fn empty_completion_retries_with_recovery_nudge_without_polluting_history() {
    let dir = TempDir::new("empty-response");
    let empty = ModelResponse {
        blocks: vec![json!({"type":"text", "text":"  "})],
        stop_reason: StopReason::EndTurn,
        usage: ResponseUsage::default(),
    };
    let transport = OverflowAndSteerTransport {
        outcomes: Mutex::new(VecDeque::from([
            // First run: two consecutive empty responses recover on attempt 3 with request-only nudge.
            Ok(empty.clone()),
            Ok(ModelResponse {
                blocks: vec![json!({"type":"thinking", "thinking":"reasoning only"})],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage::default(),
            }),
            Ok(ModelResponse {
                blocks: vec![json!({"type":"text", "text":"Done."})],
                ..empty.clone()
            }),
            // Second run: three consecutive empties exhaust the 2-retry budget and fail closed.
            Ok(ModelResponse {
                blocks: vec![],
                stop_reason: StopReason::MaxTokens,
                ..empty.clone()
            }),
            Ok(empty.clone()),
            Ok(empty),
        ])),
        seen_turns: Mutex::new(Vec::new()),
    };
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut engine = test_engine(dir.path().to_path_buf(), bundle.clone(), transport);
    let first = engine.run_prompt("first", None, &mut |_| {}).unwrap();
    assert_eq!(first.turns, 3);
    assert_eq!(first.status, "success");
    assert_eq!(first.final_text, "Done.");
    assert_eq!(bundle.replay(None).unwrap().messages.len(), 2);
    let second = engine.run_prompt("second", None, &mut |_| {}).unwrap();
    assert_eq!(second.turns, 3);
    assert_eq!(second.status, "failure");
    assert_eq!(second.critical_class.as_deref(), Some("empty-response"));
}

#[test]
fn intent_recovery_executes_tools_and_stops_on_repeated_announcements() {
    let dir = TempDir::new("intent-recovery");
    fs::write(dir.path().join("input.txt"), "42").unwrap();
    let text = |value: &str| {
        Ok(ModelResponse {
            blocks: vec![json!({"type":"text", "text":value})],
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage::default(),
        })
    };
    let transport = OverflowAndSteerTransport {
        outcomes: Mutex::new(VecDeque::from([
            text("Voy a revisar el archivo."),
            Ok(ModelResponse {
                blocks: vec![json!({"type":"tool_use", "name":"read_file", "id":"read1",
                    "input":{"path":"input.txt"}})],
                stop_reason: StopReason::ToolUse,
                usage: ResponseUsage::default(),
            }),
            text("Contiene 42."),
            text("I'll check the code."),
            text("I will review the code."),
            text("¿Me das permiso para publicar?"),
        ])),
        seen_turns: Mutex::new(Vec::new()),
    };
    let bundle = SessionBundle::new(dir.path().join("sess"));
    let mut engine = test_engine(dir.path().to_path_buf(), bundle.clone(), transport);
    let mut read_ok = false;
    let first = engine
        .run_prompt("Lee input.txt", None, &mut |event| {
            if let selt_agent::engine::EngineEvent::ToolEnd { ok, output, .. } = event {
                read_ok = ok && output.contains("42");
            }
        })
        .unwrap();
    assert!(read_ok);
    assert_eq!(first.status, "success");
    assert_eq!(first.turns, 3);
    assert_eq!(bundle.replay(None).unwrap().messages.len(), 4);
    let repeated = engine
        .run_prompt("Check the code", None, &mut |_| {})
        .unwrap();
    assert_eq!(repeated.status, "failure");
    assert_eq!(repeated.critical_class.as_deref(), Some("intent-only"));
    assert_eq!(repeated.turns, 2);
    let question = engine
        .run_prompt("prepara la publicación", None, &mut |_| {})
        .unwrap();
    assert_eq!(question.turns, 1);
    assert_eq!(question.final_text, "¿Me das permiso para publicar?");
}

fn test_engine(
    proj: PathBuf,
    bundle: SessionBundle,
    transport: OverflowAndSteerTransport,
) -> AgentEngine<OverflowAndSteerTransport> {
    AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-5-5".into(),
            cwd: proj,
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-ovf".into(),
            session_bundle: bundle,
            sidecar: SidecarWriter::noop(),
            effort: EffortLevel::Off,
            max_tokens: 1024,
            context_window: Some(200_000),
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
        transport,
    )
}
