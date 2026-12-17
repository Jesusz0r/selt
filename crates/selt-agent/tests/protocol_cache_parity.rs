//! Bloque R2 regression suite: prompt caching, normalized disjoint usage,
//! wire protocol 1:1 parity, provider header policies, and HTTP 400 fallbacks.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;

use selt_agent::cache::{
    CacheMissContext, MissCause, classify_cache_miss, count_anthropic_cache_markers,
};
use selt_agent::cache_policy::{
    CacheCapabilityGate, CacheFeature, CacheRole, CapabilityStatus, cache_identity_for,
    cache_session_seed,
};
use selt_agent::models::{
    EffortControl, EffortLevel, ModelRates, TurnTokenUsage, clamp_effort, estimate_turn_cost_usd,
    supported_effort_levels,
};
use selt_agent::projection::WireMessage;
use selt_agent::protocol::client::{ProviderTransport, UreqProviderClient};
use selt_agent::protocol::sse::SseFrame;
use selt_agent::protocol::wire::{
    StopReason, StreamAccumulator, TurnRequestParams, build_request_body,
};
use selt_agent::providers::{
    HeaderOptions, ProviderId, ProviderProtocol, provider_definition, provider_headers,
    provider_protocol,
};
use selt_agent::session::MessageRole;
use serde_json::{Value, json};

fn feed_frames(protocol: ProviderProtocol, frames: &[&str]) -> StreamAccumulator {
    let mut acc = StreamAccumulator::new(protocol);
    for data in frames {
        let frame = SseFrame {
            event: None,
            data: (*data).to_string(),
        };
        acc.feed(&frame, &mut |_| {}).unwrap();
    }
    acc
}

#[test]
fn usage_is_disjoint_across_all_four_wire_protocols_and_cost_never_double_subtracts() {
    // 1. Anthropic Messages: input_tokens is already uncached; merge message_delta.usage too.
    let anth = feed_frames(
        ProviderProtocol::AnthropicMessages,
        &[
            r#"{"type":"message_start","message":{"usage":{"input_tokens":150,"cache_read_input_tokens":9000,"cache_creation_input_tokens":850}}}"#,
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":40}}"#,
            r#"{"type":"message_stop"}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(anth.usage.uncached_input_tokens, Some(150));
    assert_eq!(anth.usage.cache_read_tokens, Some(9000));
    assert_eq!(anth.usage.cache_write_tokens, Some(850));
    assert_eq!(anth.usage.total_input_tokens(), Some(10_000));
    assert_eq!(anth.usage.output_tokens, 40);

    let rates = ModelRates {
        input_per_m: 3.0,
        output_per_m: 15.0,
        cache_read_per_m: 0.3,
        cache_write_per_m: 3.75,
    };
    let cost = estimate_turn_cost_usd(
        TurnTokenUsage {
            uncached_input_tokens: anth.usage.uncached_input_tokens.unwrap(),
            output_tokens: anth.usage.output_tokens,
            cache_read_tokens: anth.usage.cache_read_tokens.unwrap(),
            cache_write_tokens: anth.usage.cache_write_tokens.unwrap(),
            reported_usd: anth.usage.reported_usd,
        },
        rates,
    );
    let expected = (150.0 * 3.0 + 9000.0 * 0.3 + 850.0 * 3.75 + 40.0 * 15.0) / 1_000_000.0;
    assert!((cost - expected).abs() < 1e-12);

    // 2. OpenAI Responses: input_tokens is total (cached subtracted to recover uncached).
    let resp = feed_frames(
        ProviderProtocol::OpenAiResponses,
        &[
            r#"{"type":"response.output_text.delta","delta":"ok"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":1000,"output_tokens":50,"input_tokens_details":{"cached_tokens":600},"output_tokens_details":{"reasoning_tokens":80},"cost_in_usd_ticks":25000000}}}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(resp.usage.uncached_input_tokens, Some(400));
    assert_eq!(resp.usage.cache_read_tokens, Some(600));
    assert_eq!(resp.usage.total_input_tokens(), Some(1000));
    assert_eq!(resp.usage.reasoning_tokens, Some(80));
    assert!((resp.usage.reported_usd.unwrap() - 0.0025).abs() < 1e-12);

    // Provider-reported USD takes precedence over rate estimation.
    let reported_cost = estimate_turn_cost_usd(
        TurnTokenUsage {
            uncached_input_tokens: 400,
            output_tokens: 50,
            cache_read_tokens: 600,
            cache_write_tokens: 0,
            reported_usd: resp.usage.reported_usd,
        },
        rates,
    );
    assert!((reported_cost - 0.0025).abs() < 1e-12);

    // 3. OpenAI Completions: prompt_tokens is total.
    let comp = feed_frames(
        ProviderProtocol::OpenAiCompletions,
        &[
            r#"{"choices":[{"delta":{"content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":300},"cost":0.004}}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(comp.usage.uncached_input_tokens, Some(700));
    assert_eq!(comp.usage.cache_read_tokens, Some(300));
    assert_eq!(comp.usage.total_input_tokens(), Some(1000));
    assert_eq!(comp.usage.reported_usd, Some(0.004));

    // 4. Google Generate: promptTokenCount is total.
    let goog = feed_frames(
        ProviderProtocol::GoogleGenerate,
        &[
            r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"candidatesTokenCount":30,"thoughtsTokenCount":50}}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(goog.usage.uncached_input_tokens, Some(600));
    assert_eq!(goog.usage.cache_read_tokens, Some(400));
    assert_eq!(goog.usage.total_input_tokens(), Some(1000));
    assert_eq!(goog.usage.reasoning_tokens, Some(50));
}

#[test]
fn anthropic_signature_delta_appends_server_blocks_persist_and_thinking_matches_model_family() {
    let resp = feed_frames(
        ProviderProtocol::AnthropicMessages,
        &[
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 1"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_part_1"}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"_part_2"}}"#,
            r#"{"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srv_1","name":"web_search","input":{}}}"#,
            r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"rust\"}"}}"#,
            r#"{"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srv_1","content":[]}}"#,
            r#"{"type":"content_block_start","index":3,"content_block":{"type":"text","text":""}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"text_delta","text":"answer"}}"#,
            r#"{"type":"content_block_delta","index":3,"delta":{"type":"citations_delta","citation":{"type":"web_search_result_location","url":"https://example.com"}}}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":15}}"#,
            r#"{"type":"message_stop"}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();

    assert_eq!(resp.blocks.len(), 4);
    assert_eq!(resp.blocks[0]["signature"], "sig_part_1_part_2");
    assert_eq!(resp.blocks[1]["type"], "server_tool_use");
    assert_eq!(resp.blocks[1]["input"]["query"], "rust");
    assert_eq!(resp.blocks[2]["type"], "web_search_tool_result");
    assert_eq!(resp.blocks[3]["citations"][0]["url"], "https://example.com");

    let msgs = vec![WireMessage {
        role: MessageRole::User,
        content: json!("hello"),
    }];
    let tools = vec![json!({
        "name": "read_file",
        "description": "Read",
        "input_schema": { "type": "object" },
    })];

    // Claude 4.5 budget thinking + web_search_20250305 + Opus 4.5 composes output_config.effort.
    let legacy = build_request_body(&TurnRequestParams {
        provider: ProviderId::Anthropic,
        protocol: ProviderProtocol::AnthropicMessages,
        model: "claude-opus-4-5",
        system: "sys",
        messages: &msgs,
        tools: &tools,
        max_tokens: 4096,
        effort: EffortLevel::Medium,
        effort_control: EffortControl::Explicit,
        session_id: "s1",
        include_anthropic_web_search: true,
        read_only: false,
        cache_identity: None,
        anthropic_cache_markers: true,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    assert_eq!(legacy["thinking"]["type"], "enabled");
    assert_eq!(legacy["thinking"]["budget_tokens"], 8_192);
    assert_eq!(legacy["output_config"]["effort"], "medium");
    assert_eq!(legacy["tools"][1]["type"], "web_search_20250305");
    assert!(
        count_anthropic_cache_markers(
            legacy["system"].as_array().unwrap(),
            legacy["tools"].as_array().unwrap(),
            legacy["messages"].as_array().unwrap(),
        ) <= 4
    );

    // Claude 4.6+ Off emits disabled thinking; read_only omits web_search.
    let disabled = build_request_body(&TurnRequestParams {
        provider: ProviderId::Anthropic,
        protocol: ProviderProtocol::AnthropicMessages,
        model: "claude-sonnet-4-6",
        system: "sys",
        messages: &msgs,
        tools: &tools,
        max_tokens: 4096,
        effort: EffortLevel::Off,
        effort_control: EffortControl::Explicit,
        session_id: "s1",
        include_anthropic_web_search: true,
        read_only: true,
        cache_identity: None,
        anthropic_cache_markers: true,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    assert_eq!(disabled["thinking"]["type"], "disabled");
    assert!(disabled.get("output_config").is_none());
    assert_eq!(disabled["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn responses_encrypted_reasoning_breakpoints_and_grok_exclusion_round_trip() {
    let resp = feed_frames(
        ProviderProtocol::OpenAiResponses,
        &[
            r#"{"type":"response.reasoning_summary_text.delta","delta":"thinking"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_99","encrypted_content":"enc_blob_xyz","summary":[{"type":"summary_text","text":"thinking"}]}}"#,
            r#"{"type":"response.output_text.delta","delta":"done"}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":10}}}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(resp.blocks[0]["type"], "thinking");
    assert_eq!(resp.blocks[0]["signature"], "enc_blob_xyz");
    assert_eq!(resp.blocks[0]["reasoning_id"], "rs_99");

    let seed = cache_session_seed(Some("sess-42"));
    let ident = cache_identity_for(
        &seed,
        CacheRole::Main,
        ProviderId::OpenAi,
        ProviderProtocol::OpenAiResponses,
        "https://api.openai.com/v1",
    )
    .unwrap();
    assert!(ident.key.starts_with("tc1_"));
    assert!(ident.key.len() <= 64);

    let msgs = vec![
        WireMessage {
            role: MessageRole::User,
            content: json!("turn 1"),
        },
        WireMessage {
            role: MessageRole::Assistant,
            content: Value::Array(resp.blocks),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!("turn 2"),
        },
    ];
    let body = build_request_body(&TurnRequestParams {
        provider: ProviderId::OpenAi,
        protocol: ProviderProtocol::OpenAiResponses,
        model: "gpt-5.6-sol",
        system: "sys",
        messages: &msgs,
        tools: &[],
        max_tokens: 4096,
        effort: EffortLevel::High,
        effort_control: EffortControl::Explicit,
        session_id: "sess-42",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: Some(&ident),
        anthropic_cache_markers: false,
        prompt_cache_key: true,
        prompt_cache_options: true,
        prompt_cache_breakpoints: true,
    });
    assert_eq!(body["store"], false);
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(body["prompt_cache_key"], ident.key);
    assert_eq!(body["prompt_cache_options"]["mode"], "explicit");
    assert_eq!(body["reasoning"]["summary"], "auto");

    let input = body["input"].as_array().unwrap();
    assert!(input.iter().any(|item| {
        item.get("type").and_then(Value::as_str) == Some("reasoning")
            && item.get("encrypted_content").and_then(Value::as_str) == Some("enc_blob_xyz")
            && item.get("id").and_then(Value::as_str) == Some("rs_99")
    }));
    // Prefix developer block carries explicit cache breakpoint object.
    assert_eq!(
        input[0]["content"][0]["prompt_cache_breakpoint"],
        json!({ "mode": "explicit" })
    );

    // Grok on xAI must NOT emit include: ["reasoning.encrypted_content"].
    let grok = build_request_body(&TurnRequestParams {
        provider: ProviderId::Xai,
        protocol: ProviderProtocol::OpenAiResponses,
        model: "grok-4.7",
        system: "sys",
        messages: &msgs[..1],
        tools: &[],
        max_tokens: 4096,
        effort: EffortLevel::Medium,
        effort_control: EffortControl::Explicit,
        session_id: "sess-42",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: Some(&ident),
        anthropic_cache_markers: false,
        prompt_cache_key: true,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    assert!(grok.get("include").is_none());
    assert_eq!(grok["instructions"], "sys");
}

#[test]
fn completions_preserves_user_text_with_tool_results_and_google_thought_signature() {
    let comp = feed_frames(
        ProviderProtocol::OpenAiCompletions,
        &[
            r#"{"choices":[{"delta":{"reasoning":"plan","tool_calls":[{"index":1,"id":"call_b","function":{"name":"second","arguments":"{}"},"extra_content":{"google":{"thought_signature":"ts_b"}}},{"index":0,"id":"call_a","function":{"name":"first","arguments":"{}"},"extra_content":{"google":{"thought_signature":"ts_a"}}}]}}]}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(comp.stop_reason, StopReason::ToolUse);
    // Sorted by Completions tool_calls index: call_a before call_b.
    assert_eq!(comp.blocks[0]["type"], "thinking");
    assert_eq!(comp.blocks[1]["id"], "call_a");
    assert_eq!(comp.blocks[1]["thought_signature"], "ts_a");
    assert_eq!(comp.blocks[2]["id"], "call_b");
    assert_eq!(comp.blocks[2]["thought_signature"], "ts_b");

    let msgs = vec![
        WireMessage {
            role: MessageRole::Assistant,
            content: Value::Array(comp.blocks),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!([
                { "type": "tool_result", "tool_use_id": "call_a", "content": "res_a" },
                { "type": "text", "text": "[meter] turn 1" }
            ]),
        },
    ];
    let body = build_request_body(&TurnRequestParams {
        provider: ProviderId::Google,
        protocol: ProviderProtocol::OpenAiCompletions,
        model: "gemini-3-pro",
        system: "sys",
        messages: &msgs,
        tools: &[],
        max_tokens: 2048,
        effort: EffortLevel::High,
        effort_control: EffortControl::Explicit,
        session_id: "s1",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: None,
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    let wire_msgs = body["messages"].as_array().unwrap();
    // Google Gemini OpenAI-compat rejects reasoning_content, so it is omitted while preserving thought_signature.
    assert!(wire_msgs[1].get("reasoning_content").is_none());
    assert_eq!(
        wire_msgs[1]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
        "ts_a"
    );
    // Tool result AND trailing user text are BOTH preserved.
    assert_eq!(wire_msgs[2]["role"], "tool");
    assert_eq!(wire_msgs[3]["role"], "user");
    assert_eq!(wire_msgs[3]["content"], "[meter] turn 1");
    assert_eq!(body["google"]["thinking_config"]["thinking_level"], "high");
}

#[test]
fn google_generate_deduplicates_snapshots_preserves_thought_signature_and_merges_roles() {
    let goog = feed_frames(
        ProviderProtocol::GoogleGenerate,
        &[
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"step 1","thoughtSignature":"ts_think"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"step 1 step 2","thoughtSignature":"ts_think"},{"functionCall":{"id":"fc_9","name":"read_file","args":{"path":"a.rs"}},"thoughtSignature":"ts_call"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"functionCall":{"id":"fc_9","name":"read_file","args":{"path":"a.rs"}},"thoughtSignature":"ts_call"}]},"finishReason":"STOP"}]}"#,
        ],
    )
    .finish_checked(false)
    .unwrap();
    assert_eq!(goog.blocks.len(), 2);
    assert_eq!(goog.blocks[0]["thinking"], "step 1 step 2");
    assert_eq!(goog.blocks[0]["signature"], "ts_think");
    assert_eq!(goog.blocks[1]["id"], "fc_9");
    assert_eq!(goog.blocks[1]["thought_signature"], "ts_call");

    let msgs = vec![
        WireMessage {
            role: MessageRole::User,
            content: json!("part 1"),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!("part 2"),
        },
        WireMessage {
            role: MessageRole::Assistant,
            content: Value::Array(goog.blocks),
        },
        WireMessage {
            role: MessageRole::User,
            content: json!([{ "type": "tool_result", "tool_use_id": "fc_9", "content": "file body" }]),
        },
    ];
    let body = build_request_body(&TurnRequestParams {
        provider: ProviderId::OpenCodeZen,
        protocol: ProviderProtocol::GoogleGenerate,
        model: "gemini-3.7-flash",
        system: "sys",
        messages: &msgs,
        tools: &[],
        max_tokens: 100_000,
        effort: EffortLevel::Medium,
        effort_control: EffortControl::Explicit,
        session_id: "s1",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: None,
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: false,
        prompt_cache_breakpoints: false,
    });
    assert_eq!(body["generationConfig"]["maxOutputTokens"], 65_536);
    let contents = body["contents"].as_array().unwrap();
    // Adjacent user messages merged into one content entry with 2 parts.
    assert_eq!(contents.len(), 3);
    assert_eq!(contents[0]["parts"].as_array().unwrap().len(), 2);
    assert_eq!(contents[1]["parts"][0]["thoughtSignature"], "ts_think");
    assert_eq!(contents[1]["parts"][1]["thoughtSignature"], "ts_call");
    assert_eq!(contents[1]["parts"][1]["functionCall"]["id"], "fc_9");
    assert_eq!(
        contents[2]["parts"][0]["functionResponse"]["response"]["output"],
        "file body"
    );
    assert_eq!(contents[2]["parts"][0]["functionResponse"]["id"], "fc_9");
}

#[test]
fn provider_headers_effort_clamp_up_and_truncated_stream_detection_match_v0180() {
    // Zen GoogleGenerate strips bearer/x-api-key/anthropic-version and uses x-goog-api-key.
    let zen_goog = provider_headers(
        ProviderId::OpenCodeZen,
        "zen-tok",
        &HeaderOptions {
            protocol: Some(ProviderProtocol::GoogleGenerate),
            ..Default::default()
        },
    );
    assert_eq!(
        zen_goog.get("x-goog-api-key").map(String::as_str),
        Some("zen-tok")
    );
    assert!(!zen_goog.contains_key("authorization"));
    assert!(!zen_goog.contains_key("x-api-key"));
    assert!(!zen_goog.contains_key("anthropic-version"));

    // xAI sends x-grok-conv-id on both Responses and Completions.
    let xai_resp = provider_headers(
        ProviderId::Xai,
        "xai-tok",
        &HeaderOptions {
            session_id: Some("conv-1".into()),
            protocol: Some(ProviderProtocol::OpenAiResponses),
            ..Default::default()
        },
    );
    assert_eq!(
        xai_resp.get("x-grok-conv-id").map(String::as_str),
        Some("conv-1")
    );
    let xai_comp = provider_headers(
        ProviderId::Xai,
        "xai-tok",
        &HeaderOptions {
            session_id: Some("conv-1".into()),
            protocol: Some(ProviderProtocol::OpenAiCompletions),
            ..Default::default()
        },
    );
    assert_eq!(
        xai_comp.get("x-grok-conv-id").map(String::as_str),
        Some("conv-1")
    );

    // Codex session headers + turn state.
    let codex = provider_headers(
        ProviderId::OpenAiCodex,
        "codex-tok",
        &HeaderOptions {
            session_id: Some("sid-1".into()),
            codex_turn_state: Some("ts-abc".into()),
            protocol: Some(ProviderProtocol::OpenAiCodexResponses),
            ..Default::default()
        },
    );
    assert_eq!(codex.get("session-id").map(String::as_str), Some("sid-1"));
    assert_eq!(
        codex.get("x-client-request-id").map(String::as_str),
        Some("sid-1")
    );
    assert_eq!(
        codex.get("x-codex-turn-state").map(String::as_str),
        Some("ts-abc")
    );

    // Copilot default base URL and AnthropicMessages version header.
    assert_eq!(
        provider_definition(ProviderId::GithubCopilot).base_url,
        "https://api.individual.githubcopilot.com"
    );
    let copilot_anth = provider_headers(
        ProviderId::GithubCopilot,
        "cop-tok",
        &HeaderOptions {
            protocol: Some(ProviderProtocol::AnthropicMessages),
            ..Default::default()
        },
    );
    assert_eq!(
        copilot_anth.get("anthropic-version").map(String::as_str),
        Some("2023-06-01")
    );
    assert!(!copilot_anth.contains_key("accept"));

    // Google provider always speaks OpenAiCompletions against v1beta/openai.
    assert_eq!(
        provider_protocol(
            ProviderId::Google,
            "gemini-4-neon",
            Some(&["/generateContent"])
        ),
        ProviderProtocol::OpenAiCompletions
    );

    // clamp_effort walks UP first (Gemini 3 Pro only supports [Low, High], so Medium -> High).
    let g3_pro = supported_effort_levels(
        ProviderId::Google,
        "gemini-3-pro",
        ProviderProtocol::GoogleGenerate,
        None,
    );
    assert_eq!(g3_pro, vec![EffortLevel::Low, EffortLevel::High]);
    assert_eq!(
        clamp_effort(EffortLevel::Medium, &g3_pro),
        (EffortLevel::High, EffortControl::Explicit)
    );

    // Truncated stream without terminal event fails finish_checked.
    let truncated = feed_frames(
        ProviderProtocol::OpenAiResponses,
        &[r#"{"type":"response.output_text.delta","delta":"partial"}"#],
    );
    assert!(!truncated.salvage_blocks().is_empty());
    assert!(truncated.finish_checked(false).is_err());

    // 13-cause cache miss classifier distinguishes policy fallback vs idle expiry.
    assert_eq!(
        classify_cache_miss(
            Some(10_000),
            12_000,
            1_000,
            CacheMissContext {
                policy_fallback: true,
                ..Default::default()
            }
        )
        .unwrap()
        .cause,
        MissCause::CachePolicyFallback
    );
    assert_eq!(
        classify_cache_miss(
            Some(10_000),
            12_000,
            1_000,
            CacheMissContext {
                idle_expired: true,
                ..Default::default()
            }
        )
        .unwrap()
        .cause,
        MissCause::IdleExpired
    );
}

#[test]
fn ureq_client_handles_http_400_cache_and_effort_fallbacks_and_codex_turn_state() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let captured_headers = Arc::new(Mutex::new(Vec::<BTreeMap<String, String>>::new()));
    let captured_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let h_srv = Arc::clone(&captured_headers);
    let b_srv = Arc::clone(&captured_bodies);

    // 3 requests:
    // 1) Responses POST -> 400 rejecting prompt_cache_options
    // 2) Retry without prompt_cache_options -> 200 SSE with x-codex-turn-state header
    // 3) Second turn -> verifies x-codex-turn-state header echoed back
    let server = thread::spawn(move || {
        for idx in 0..3 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            let _ = reader.read_line(&mut line);
            let mut hdrs = BTreeMap::new();
            let mut content_len = 0usize;
            loop {
                line.clear();
                let n = reader.read_line(&mut line).unwrap();
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    let key = k.trim().to_ascii_lowercase();
                    let val = v.trim().to_string();
                    if key == "content-length" {
                        content_len = val.parse().unwrap_or(0);
                    }
                    hdrs.insert(key, val);
                }
            }
            let mut body_buf = vec![0u8; content_len];
            reader.read_exact(&mut body_buf).unwrap();
            let body_json: Value = serde_json::from_slice(&body_buf).unwrap_or(Value::Null);
            h_srv.lock().unwrap().push(hdrs);
            b_srv.lock().unwrap().push(body_json);

            if idx == 0 {
                let err = r#"{"error":{"message":"Unknown parameter: prompt_cache_options"}}"#;
                let resp = format!(
                    "HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    err.len(),
                    err
                );
                stream.write_all(resp.as_bytes()).unwrap();
            } else {
                let sse = concat!(
                    "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
                    "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":50,\"output_tokens\":5}}}\n\n"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nx-codex-turn-state: state-tok-42\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    sse.len(),
                    sse
                );
                stream.write_all(resp.as_bytes()).unwrap();
            }
        }
    });

    let gate = Arc::new(CacheCapabilityGate::new());
    let base_url = format!("http://{addr}");
    let client =
        UreqProviderClient::new(ProviderId::OpenAiCodex, base_url.clone(), BTreeMap::new())
            .with_cache_gate(Arc::clone(&gate));
    let cancel = AtomicBool::new(false);
    let msgs = vec![WireMessage {
        role: MessageRole::User,
        content: json!("hi"),
    }];
    let codex_cache_id = selt_agent::cache_policy::CacheIdentity {
        key: "tc1_codex_main".into(),
        role: CacheRole::Main,
        provider: ProviderId::OpenAiCodex,
        protocol: ProviderProtocol::OpenAiCodexResponses,
        route: "codex-main".into(),
    };
    let params = TurnRequestParams {
        provider: ProviderId::OpenAiCodex,
        protocol: ProviderProtocol::OpenAiCodexResponses,
        model: "gpt-5.6-sol",
        system: "sys",
        messages: &msgs,
        tools: &[],
        max_tokens: 1024,
        effort: EffortLevel::Medium,
        effort_control: EffortControl::Explicit,
        session_id: "sess-codex",
        include_anthropic_web_search: false,
        read_only: false,
        cache_identity: Some(&codex_cache_id),
        anthropic_cache_markers: false,
        prompt_cache_key: false,
        prompt_cache_options: true,
        prompt_cache_breakpoints: true,
    };

    let r1 = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
    assert_eq!(r1.blocks[0]["text"], "ok");
    assert_eq!(
        gate.observe(
            ProviderId::OpenAiCodex,
            ProviderProtocol::OpenAiCodexResponses,
            &base_url,
            "gpt-5.6-sol",
            CacheFeature::PromptCacheOptions,
        )
        .status,
        CapabilityStatus::Rejected
    );

    let r2 = client.stream_turn(&params, &cancel, &mut |_| {}).unwrap();
    assert_eq!(r2.blocks[0]["text"], "ok");
    server.join().unwrap();

    let hdrs = captured_headers.lock().unwrap();
    let bodies = captured_bodies.lock().unwrap();
    assert_eq!(hdrs.len(), 3);
    assert_eq!(
        hdrs[0].get("accept").map(String::as_str),
        Some("text/event-stream")
    );
    assert!(bodies[0].get("prompt_cache_options").is_some());
    assert!(bodies[1].get("prompt_cache_options").is_none());
    assert_eq!(
        hdrs[2].get("x-codex-turn-state").map(String::as_str),
        Some("state-tok-42")
    );
}
