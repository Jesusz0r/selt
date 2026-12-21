//! Bloque C end-to-end tests: multimodal wire serialization, persistent AgentEngine
//! with shared live SteeringQueue, summary-model compaction, Trace v2 + USD meter,
//! and TUI Ctrl+R / Ctrl+P / OSC 8 entry-specific folding / image attachments.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use selt_agent::catalog::{CatalogRouteHints, ModelInfo};
use selt_agent::engine::{AgentConfig, AgentEngine, EngineEvent, SubagentRuntimeConfig};
use selt_agent::engine_runtime::TurnConfigUpdate;
use selt_agent::front_matter::{FrontMatterOpts, build_frozen_system};
use selt_agent::host_images::{AttachedImage, consume_pending_images};
use selt_agent::models::{EffortControl, EffortLevel};
use selt_agent::projection::WireMessage;
use selt_agent::protocol::client::ProviderTransport;
use selt_agent::protocol::wire::{
    ModelResponse, ResponseUsage, StopReason, StreamDelta, TurnRequestParams, build_request_body,
};
use selt_agent::providers::{ProviderId, ProviderProtocol};
use selt_agent::rates::parse_models_dev_catalog;
use selt_agent::session::{MessageRole, SessionBundle};
use selt_agent::sidecar::SidecarWriter;
use selt_agent::trace::{INDEX_FILE, MANIFEST_FILE, TraceWriter};
use selt_agent::tui::{TuiAction, TuiApp, TuiKey, TuiSessionConfig, parse_key_bytes, render_frame};
use selt_shared::permissions::{AgentPermissionMode, ProjectPermissionRules};
use serde_json::{Value, json};
use uuid::Uuid;

fn make_temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("selt-{tag}-{}", Uuid::new_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

struct MockTransport {
    recorded_models: Mutex<Vec<String>>,
    recorded_bodies: Mutex<Vec<Value>>,
    responses: Mutex<Vec<ModelResponse>>,
}

impl MockTransport {
    fn new(responses: Vec<ModelResponse>) -> Self {
        Self {
            recorded_models: Mutex::new(Vec::new()),
            recorded_bodies: Mutex::new(Vec::new()),
            responses: Mutex::new(responses),
        }
    }
}

impl ProviderTransport for MockTransport {
    fn stream_turn(
        &self,
        params: &TurnRequestParams<'_>,
        _cancel: &AtomicBool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<ModelResponse, String> {
        self.recorded_models
            .lock()
            .unwrap()
            .push(params.model.to_string());
        self.recorded_bodies
            .lock()
            .unwrap()
            .push(build_request_body(params));
        let mut q = self.responses.lock().unwrap();
        let resp = if q.is_empty() {
            ModelResponse {
                blocks: vec![json!({ "type": "text", "text": "ok" })],
                stop_reason: StopReason::EndTurn,
                usage: ResponseUsage {
                    uncached_input_tokens: Some(1_000),
                    cache_read_tokens: Some(500),
                    cache_write_tokens: Some(0),
                    output_tokens: 100,
                    reasoning_tokens: None,
                    reported_usd: None,
                },
            }
        } else {
            q.remove(0)
        };
        for b in &resp.blocks {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                on_delta(StreamDelta::Text(t.to_string()));
            }
        }
        Ok(resp)
    }
}

#[test]
fn multimodal_image_blocks_serialize_across_all_four_wire_protocols() {
    let img_block = json!({
        "type": "image",
        "source": {
            "type": "base64",
            "media_type": "image/png",
            "data": "iVBORw0KGgo=",
        }
    });
    let msgs = [WireMessage {
        role: MessageRole::User,
        content: Value::Array(vec![
            json!({ "type": "text", "text": "Describe this screenshot." }),
            img_block,
        ]),
    }];

    let make = |provider, protocol, model| TurnRequestParams {
        provider,
        protocol,
        model,
        system: "sys",
        messages: &msgs,
        tools: &[],
        max_tokens: 512,
        effort: EffortLevel::Off,
        effort_control: EffortControl::ProviderDefault,
        session_id: "sess-img",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: None,
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    };

    // 1. Anthropic Messages
    let anth = build_request_body(&make(
        ProviderId::Anthropic,
        ProviderProtocol::AnthropicMessages,
        "claude-sonnet-4-6",
    ));
    assert_eq!(anth["messages"][0]["content"][1]["type"], "image");
    assert_eq!(
        anth["messages"][0]["content"][1]["source"]["media_type"],
        "image/png"
    );

    // 2. OpenAI Responses
    let resp = build_request_body(&make(
        ProviderId::OpenAi,
        ProviderProtocol::OpenAiResponses,
        "gpt-5.4",
    ));
    let user_item = &resp["input"][1];
    assert_eq!(user_item["content"][1]["type"], "input_image");
    assert_eq!(
        user_item["content"][1]["image_url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    // 3. OpenAI Chat Completions
    let comp = build_request_body(&make(
        ProviderId::OpenCodeGo,
        ProviderProtocol::OpenAiCompletions,
        "deepseek-v4.1-flash",
    ));
    assert_eq!(comp["messages"][1]["content"][1]["type"], "image_url");
    assert_eq!(
        comp["messages"][1]["content"][1]["image_url"]["url"],
        "data:image/png;base64,iVBORw0KGgo="
    );

    // 4. Gemini generateContent
    let goog = build_request_body(&make(
        ProviderId::Google,
        ProviderProtocol::GoogleGenerate,
        "gemini-2.5-pro",
    ));
    assert_eq!(
        goog["contents"][0]["parts"][1]["inlineData"]["mimeType"],
        "image/png"
    );
    assert_eq!(
        goog["contents"][0]["parts"][1]["inlineData"]["data"],
        "iVBORw0KGgo="
    );
}

#[test]
fn persistent_engine_writes_trace_v2_usd_meter_plan_event_and_summary_compacts() {
    let dir = make_temp_dir("blockc-engine");
    let bundle_dir = dir.join("bundle");
    let events_dir = dir.join("events");
    fs::create_dir_all(&events_dir).unwrap();

    // Seed rate catalog with Anthropic sonnet pricing.
    let rates = Arc::new(parse_models_dev_catalog(
        &json!({
            "version": "2026-12",
            "anthropic": {
                "models": {
                    "claude-sonnet-4-6": {
                        "limit": { "context": 200000 },
                        "cost": { "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75 }
                    }
                }
            }
        }),
        "2026-12-15T00:00:00Z",
    ));

    let transport = MockTransport::new(vec![
        ModelResponse {
            blocks: vec![json!({ "type": "text", "text": "## Plan\n- [ ] Update src/main.rs" })],
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage {
                uncached_input_tokens: Some(100_000),
                cache_read_tokens: Some(200_000),
                cache_write_tokens: Some(0),
                output_tokens: 10_000,
                reasoning_tokens: None,
                reported_usd: None,
            },
        },
        ModelResponse {
            blocks: vec![json!({ "type": "text", "text": "Second turn handled." })],
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage {
                uncached_input_tokens: Some(10_000),
                cache_read_tokens: Some(200_000),
                cache_write_tokens: Some(0),
                output_tokens: 2_000,
                reasoning_tokens: None,
                reported_usd: None,
            },
        },
        // Third turn response (used by compact_now summary model)
        ModelResponse {
            blocks: vec![
                json!({ "type": "text", "text": "Summary: planned main.rs edit and ran turn 2." }),
            ],
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage {
                uncached_input_tokens: Some(500),
                cache_read_tokens: Some(0),
                cache_write_tokens: Some(0),
                output_tokens: 60,
                reasoning_tokens: None,
                reported_usd: None,
            },
        },
    ]);

    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-6".into(),
            cwd: dir.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-c".into(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::new(Some(events_dir.clone()), Some("term-c".into()), 1),
            effort: EffortLevel::Medium,
            max_tokens: 2048,
            context_window: Some(200_000),
            catalog_hints: CatalogRouteHints::default(),
            permission_mode: AgentPermissionMode::Ask,
            permission_rules: ProjectPermissionRules::default(),
            plan_mode: true,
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
    );
    engine.set_rate_catalog(rates);

    // Push a shared steering message to verify thread-safe SteeringQueue handle works.
    let shared_steering = engine.steering.clone();
    shared_steering.push_shared("steer note".into()).unwrap();
    assert_eq!(engine.steering.len(), 1);
    let _ = engine.steering.drain_all();

    let mut meters = Vec::new();
    let img = AttachedImage {
        id: "shot.png".into(),
        label: "shot.png".into(),
        mime_type: "image/png".into(),
        bytes_len: 128,
        data_b64: "iVBORw0KGgo=".into(),
    };
    let s1 = engine
        .run_prompt_with_images("Plan work", &[img.to_wire_block()], None, &mut |ev| {
            if let EngineEvent::Meter(m) = ev {
                meters.push(m);
            }
        })
        .unwrap();

    // USD cost: 100k*$3/1M ($0.30) + 200k*$0.3/1M ($0.06) + 10k*$15/1M ($0.15) = $0.51
    let usd = s1.last_call_cost_usd.expect("expected computed USD cost");
    assert!((usd - 0.51).abs() < 1e-6, "got {usd}");
    assert!(meters.iter().any(|m| m.contains("$0.510")), "{meters:?}");

    // Sidecar emitted `plan` event because plan_mode was true.
    let sidecar_raw = fs::read_to_string(events_dir.join("term-c.jsonl")).unwrap();
    assert!(sidecar_raw.contains("\"type\":\"plan\""));

    // Trace v2 files created under bundle_dir/traces.
    let traces_dir = bundle_dir.join("traces");
    assert!(traces_dir.join("turn-0001.json").exists());
    assert!(traces_dir.join(MANIFEST_FILE).exists());
    assert!(traces_dir.join(INDEX_FILE).exists());
    let manifest = TraceWriter::load_manifest(&traces_dir).unwrap().unwrap();
    assert_eq!(manifest.entries.len(), 1);

    // Update turn config on the SAME persistent engine and run a second turn.
    engine.update_turn_config(TurnConfigUpdate {
        model: "claude-sonnet-4-6".into(),
        effort: EffortLevel::Low,
        context_window: Some(200_000),
        catalog_hints: CatalogRouteHints::default(),
        permission_mode: AgentPermissionMode::Ask,
        permission_rules: ProjectPermissionRules::default(),
        plan_mode: false,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let _s2 = engine
        .run_prompt("Follow-up turn", None, &mut |_| {})
        .unwrap();

    // Add a couple more messages so summarization has a non-empty span and run compact_now().
    for i in 0..4 {
        let _ = engine
            .run_prompt(
                &format!("Extra turn {i} with context text"),
                None,
                &mut |_| {},
            )
            .unwrap();
    }
    let compact = engine.compact_now().unwrap();
    assert!(compact.summarized);
    assert!(compact.used_summary_model);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn tui_supports_ctrl_r_ctrl_p_osc8_entry_fold_and_pending_images() {
    let dir = make_temp_dir("blockc-tui");
    let diag = build_frozen_system(&FrontMatterOpts {
        cwd: dir.clone(),
        user_agents_path: None,
        user_skill_dir: None,
        date_override: None,
        include_probes: false,
        memory_root: None,
        project_key: None,
    })
    .diagnostics;
    let mut app = TuiApp::new(TuiSessionConfig {
        provider: Some(ProviderId::Anthropic),
        model: "claude-sonnet-4-6".into(),
        cwd: dir.clone(),
        effort: EffortLevel::Medium,
        context_window: 200_000,
        permission_mode: AgentPermissionMode::Ask,
        plan_mode: false,
        diagnostics: diag,
        skills: Vec::new(),
    });
    app.catalogs.insert(
        ProviderId::Anthropic,
        vec![
            ModelInfo {
                id: "claude-sonnet-4-6".into(),
                name: Some("Claude Sonnet 4.6".into()),
                context: Some(200_000),
                context_ceiling: None,
                output_limit: None,
                supported_endpoints: Vec::new(),
                reasoning_levels: Vec::new(),
                aliases: Vec::new(),
                supported_parameters: Vec::new(),
                reasoning_supported: Some(true),
            },
            ModelInfo {
                id: "claude-opus-4-6".into(),
                name: Some("Claude Opus 4.6".into()),
                context: Some(200_000),
                context_ceiling: None,
                output_limit: None,
                supported_endpoints: Vec::new(),
                reasoning_levels: Vec::new(),
                aliases: Vec::new(),
                supported_parameters: Vec::new(),
                reasoning_supported: Some(true),
            },
        ],
    );

    // Ctrl+P decodes as CycleModel and cycles directly to next catalog model.
    assert_eq!(parse_key_bytes(&[0x10]), vec![TuiKey::CycleModel]);
    assert_eq!(parse_key_bytes(&[0x0c]), vec![TuiKey::ModelPicker]);
    assert_eq!(
        app.handle_key(TuiKey::CycleModel),
        TuiAction::RunSlash("/model anthropic/claude-opus-4-6".into())
    );

    // Ctrl+R reverse-i-search filters history and restores on Enter / cancels on Esc.
    app.history = vec![
        "git status".into(),
        "cargo test -p selt-agent".into(),
        "explain cache policy".into(),
    ];
    app.handle_key(TuiKey::CtrlR);
    assert!(app.reverse_search.is_some());
    app.handle_key(TuiKey::Char('c'));
    app.handle_key(TuiKey::Char('a'));
    app.handle_key(TuiKey::Char('r'));
    assert_eq!(
        app.current_reverse_match(),
        Some("cargo test -p selt-agent")
    );
    let rs_frame = render_frame(&app, 100, 24);
    assert!(rs_frame.contains("reverse-i-search"));
    app.handle_key(TuiKey::Enter);
    assert!(app.reverse_search.is_none());
    assert_eq!(app.composer, "cargo test -p selt-agent");
    app.composer.clear();
    app.cursor_chars = 0;

    // OSC 8 entry-specific fold links toggle the exact entry id.
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "c1".into(),
        name: "read_file".into(),
        path: Some("a.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "c1".into(),
        name: "read_file".into(),
        ok: true,
        entry_id: 1,
        output: "fn a() {}".into(),
    });
    app.apply_engine_event(&EngineEvent::ToolStart {
        call_id: "c2".into(),
        name: "read_file".into(),
        path: Some("b.rs".into()),
    });
    app.apply_engine_event(&EngineEvent::ToolEnd {
        call_id: "c2".into(),
        name: "read_file".into(),
        ok: true,
        entry_id: 2,
        output: "fn b() {}".into(),
    });
    let frame = render_frame(&app, 100, 24);
    assert!(frame.contains("selt-transcript://1"));
    assert!(frame.contains("selt-transcript://2"));

    // Toggling id 1 expands ONLY tool 1, leaving tool 2 collapsed.
    app.handle_key(TuiKey::HostToggleFold("selt-transcript://1".into()));
    let states: Vec<bool> = app
        .entries
        .iter()
        .filter_map(|e| match e {
            selt_agent::tui::TranscriptEntry::Tool { expanded, .. } => Some(*expanded),
            _ => None,
        })
        .collect();
    assert_eq!(states, vec![true, false]);

    // HostRefresh triggers PollPendingImages; staged PNG renders chip and Backspace removes it.
    assert_eq!(
        app.handle_key(TuiKey::HostRefresh),
        TuiAction::PollPendingImages
    );
    let pending = dir.join("pending-images-term-9");
    fs::create_dir_all(&pending).unwrap();
    fs::write(
        pending.join("img-1.png"),
        b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
    )
    .unwrap();
    let imgs = consume_pending_images(&dir, "term-9", 8);
    assert_eq!(app.attach_images(imgs), 1);
    app.last_call_cost_usd = Some(0.0123);
    let img_frame = render_frame(&app, 100, 24);
    assert!(img_frame.contains("[img: img-1.png"));
    assert!(img_frame.contains("$0.012"));

    // Backspace on empty composer pops the attached image.
    app.handle_key(TuiKey::Backspace);
    assert!(app.attached_images.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn steering_injects_task_continuity_overlay_and_preserves_clean_user_message() {
    use selt_agent::protocol::client::ProviderTransport;
    use selt_agent::protocol::wire::{ModelResponse, ResponseUsage, StopReason, TurnRequestParams};
    use selt_agent::session::ReplayContent;
    use std::sync::{Arc, Mutex};

    struct SteerCaptureTransport {
        steering: selt_agent::engine::SteeringQueue,
        captured: Arc<Mutex<Vec<Vec<serde_json::Value>>>>,
        step: Mutex<usize>,
    }

    impl ProviderTransport for SteerCaptureTransport {
        fn stream_turn(
            &self,
            params: &TurnRequestParams<'_>,
            _cancel: &AtomicBool,
            _on_delta: &mut dyn FnMut(selt_agent::protocol::wire::StreamDelta),
        ) -> Result<ModelResponse, String> {
            let msgs: Vec<serde_json::Value> = params
                .messages
                .iter()
                .map(|m| serde_json::json!({ "role": format!("{:?}", m.role), "content": m.content }))
                .collect();
            self.captured.lock().unwrap().push(msgs);

            let mut step = self.step.lock().unwrap();
            let cur = *step;
            *step += 1;
            let resp = match cur {
                0 => {
                    // Simulate user steering arriving mid-turn while the model finishes turn 1.
                    self.steering
                        .push_shared("arregla el estilo del botón".into())
                        .unwrap();
                    ModelResponse {
                        blocks: vec![
                            serde_json::json!({ "type": "text", "text": "Working on feature..." }),
                        ],
                        stop_reason: StopReason::EndTurn,
                        usage: ResponseUsage {
                            uncached_input_tokens: Some(100),
                            output_tokens: 20,
                            ..Default::default()
                        },
                    }
                }
                1 => {
                    // Second steering in the same run must also receive its own continuity overlay.
                    self.steering
                        .push_shared("y revisa el padding del header".into())
                        .unwrap();
                    ModelResponse {
                        blocks: vec![
                            serde_json::json!({ "type": "text", "text": "Fixed button style." }),
                        ],
                        stop_reason: StopReason::EndTurn,
                        usage: ResponseUsage {
                            uncached_input_tokens: Some(150),
                            output_tokens: 20,
                            ..Default::default()
                        },
                    }
                }
                _ => ModelResponse {
                    blocks: vec![
                        serde_json::json!({ "type": "text", "text": "Fixed both styles and completed the feature." }),
                    ],
                    stop_reason: StopReason::EndTurn,
                    usage: ResponseUsage {
                        uncached_input_tokens: Some(200),
                        output_tokens: 25,
                        ..Default::default()
                    },
                },
            };
            Ok(resp)
        }
    }

    let dir = std::env::temp_dir().join(format!("selt-steer-cont-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let bundle_dir = dir.join("bundle");
    fs::create_dir_all(&bundle_dir).unwrap();

    let captured = Arc::new(Mutex::new(Vec::new()));
    let steering = selt_agent::engine::SteeringQueue::default();
    let transport = SteerCaptureTransport {
        steering: steering.clone(),
        captured: Arc::clone(&captured),
        step: Mutex::new(0),
    };
    let mut engine = AgentEngine::new(
        AgentConfig {
            provider: ProviderId::Anthropic,
            model: "claude-sonnet-4-6".into(),
            cwd: dir.clone(),
            user_agents_path: None,
            user_skill_dir: None,
            session_id: "sess-steer".into(),
            session_bundle: SessionBundle::new(&bundle_dir),
            sidecar: SidecarWriter::new(None, None, 1),
            effort: EffortLevel::Medium,
            max_tokens: 1024,
            context_window: Some(200_000),
            catalog_hints: CatalogRouteHints::default(),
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
    );
    engine.steering = steering;

    let summary = engine
        .run_prompt(
            "Implementa la feature completa de facturación",
            None,
            &mut |_| {},
        )
        .unwrap();
    assert_eq!(summary.turns, 3);

    let reqs = captured.lock().unwrap();
    assert_eq!(reqs.len(), 3);
    let req2_str = serde_json::to_string(&reqs[1]).unwrap();
    assert!(
        req2_str.contains("Mid-task user steering #1")
            && req2_str.contains("Implementa la feature completa de facturación")
            && req2_str.contains("resume and finish the original task completely")
            && req2_str.contains("arregla el estilo del botón"),
        "turn 2 must carry steering #1 continuity overlay + user steering text: {req2_str}"
    );
    let req3_str = serde_json::to_string(&reqs[2]).unwrap();
    assert!(
        req3_str.contains("Mid-task user steering #2")
            && req3_str.contains("y revisa el padding del header"),
        "turn 3 must carry steering #2 continuity overlay without dedup suppression: {req3_str}"
    );

    // Persisted session bundle keeps the raw user steering message clean (overlay is request-only).
    let replayed = SessionBundle::new(&bundle_dir).replay(None).unwrap();
    let user_texts: Vec<String> = replayed
        .messages
        .iter()
        .filter_map(|m| match &m.content {
            ReplayContent::Text(t) if m.role == selt_agent::session::MessageRole::User => {
                Some(t.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        user_texts,
        vec![
            "Implementa la feature completa de facturación",
            "arregla el estilo del botón",
            "y revisa el padding del header",
        ]
    );

    let _ = fs::remove_dir_all(&dir);
}
