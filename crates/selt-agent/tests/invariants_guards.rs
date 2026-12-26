//! Phase 4 Block 4A invariant tests for reclaim, compaction, cache, stall,
//! No Quiet Wins, tool eligibility, and bounded dispatch planning.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use selt_agent::cache::{
    CACHE_MISS_NOISE_FLOOR, CacheUsageTracker, MissCause, anthropic_cache_mark,
    attribute_cache_miss, build_cached_prefix, stamp_history_cache, strip_anthropic_cache_markers,
};
use selt_agent::compaction::{
    PROTECT_TURNS, SummarizeMode, compact_cost_token_threshold, compaction_pressure,
    extract_file_inventory, plan_emergency_overflow_stub, plan_last_resort_truncation,
    plan_summarization_span, should_compact_for_cache_cost,
};
use selt_agent::quiet_wins::{
    MAX_PAUSE_TURN_CONTINUATIONS, NO_QUIET_WINS_CLASS, PauseTurnTracker, TicketRunGuard,
    ToolOutcomeRecord, apply_no_quiet_wins,
};
use selt_agent::reclaim::{ReclaimPlanOptions, plan_reclamation};
use selt_agent::session::{MessageRole, ReplayContent, ReplayMessage};
use selt_agent::stall::{StallMonitor, StallVerdict, ToolTurnCall};
use selt_agent::tool_dispatch::{
    SchemaType, TOOL_CALL_ARGUMENT_ERROR, ToolDispatchCall, ToolSchema, decode_tool_call_arguments,
    plan_tool_waves, provider_tool_admission_error, validate_builtin_input,
};
use selt_agent::tool_eligibility::{
    SessionToolScope, mcp_discovery_declared, plan_turn_rejects_tool, read_only_rejects_tool,
    session_omits_tool,
};

#[test]
fn reclaim_compaction_and_file_inventory_invariants() {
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
        let big = if turn == 0 {
            "B".repeat(6_000)
        } else {
            "ok".to_string()
        };
        msgs.push(ReplayMessage {
            role: MessageRole::Assistant,
            content: ReplayContent::Blocks(vec![
                json!({
                    "type": "tool_use",
                    "id": format!("call_{turn}"),
                    "name": if turn == 0 { "read_file" } else { "edit" },
                    "input": { "path": format!("src/f{turn}.rs") },
                }),
                json!({
                    "type": "tool_result",
                    "tool_use_id": format!("call_{turn}"),
                    "content": big,
                }),
            ]),
            sseq: sseq_a,
            tokens: None,
        });
    }

    // Protected turns (newest 2 user prompts) remain untouched even when window is tight.
    let picks = plan_reclamation(
        &msgs,
        &ReclaimPlanOptions {
            system_tokens: 500,
            tool_schema_tokens: 0,
            usable_window: 1_000,
            protect_turns: PROTECT_TURNS,
            billed_tokens: None,
        },
    );
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].target.sseq, 2);

    let inv = extract_file_inventory(&msgs);
    assert_eq!(inv.files_read, vec!["src/f0.rs".to_string()]);
    assert_eq!(
        inv.files_modified,
        vec![
            "src/f1.rs".to_string(),
            "src/f2.rs".to_string(),
            "src/f3.rs".to_string()
        ]
    );

    assert_eq!(compaction_pressure(1200, Some(1500), 100), 1600);
    // Authoritative billed tokens must not be overridden upward by conservative bytes/3 estimates.
    assert_eq!(compaction_pressure(165_000, Some(112_000), 1_500), 113_500);
    assert_eq!(compaction_pressure(165_000, None, 1_500), 165_000);
    // When billed tokens are comfortably below HIGH_WATER, over-estimated bytes/3 must not prune.
    let no_false_prune = plan_reclamation(
        &msgs,
        &ReclaimPlanOptions {
            system_tokens: 0,
            tool_schema_tokens: 0,
            usable_window: 2_700,
            protect_turns: PROTECT_TURNS,
            billed_tokens: Some(1_400),
        },
    );
    assert!(no_false_prune.is_empty());
    assert_eq!(compact_cost_token_threshold(Some(1_000_000)), 500_000);
    assert!(should_compact_for_cache_cost(
        Some(550_000),
        Some(0.25),
        Some(1_000_000)
    ));
    assert!(!should_compact_for_cache_cost(
        Some(550_000),
        Some(0.95),
        Some(1_000_000)
    ));

    let span = plan_summarization_span(&msgs, 1_000, 950, SummarizeMode::Auto).unwrap();
    assert!(span.evict_count >= 1);
    assert!(plan_last_resort_truncation(&msgs, 1_000, 950) >= 1);

    let overflow = plan_emergency_overflow_stub(&msgs[..2]).unwrap();
    assert_eq!(overflow.sseq, 2);
}

#[test]
fn cache_markers_coalescing_attribution_and_usage_tracker() {
    let tools = vec![
        json!({ "name": "a", "cache_control": { "type": "ephemeral" } }),
        json!({ "name": "b", "cache_control": { "type": "ephemeral" } }),
        json!({ "name": "c", "cache_control": { "type": "ephemeral" } }),
        json!({ "name": "d" }),
        json!({ "name": "e", "cache_control": { "type": "ephemeral" } }),
    ];
    let prefix = build_cached_prefix("sys", &tools);
    assert_eq!(prefix.system[0]["cache_control"], anthropic_cache_mark());
    let tool_marks = prefix
        .tools
        .iter()
        .filter(|t| t.get("cache_control").is_some())
        .count();
    assert_eq!(tool_marks, 3);

    // Consecutive tool_use / tool_result runs coalesce inside the 20-block lookback.
    let mut blocks = vec![json!({ "type": "text", "text": "keep" })];
    for i in 0..25 {
        blocks.push(json!({
            "type": "tool_result",
            "tool_use_id": format!("id_{i}"),
            "content": "res"
        }));
    }
    let stamped = stamp_history_cache(&[json!({ "role": "user", "content": blocks })]);
    let arr = stamped[0]["content"].as_array().unwrap();
    assert_eq!(arr.last().unwrap()["cache_control"], anthropic_cache_mark());

    let stripped = strip_anthropic_cache_markers(&json!({
        "system": prefix.system,
        "tools": prefix.tools,
        "messages": stamped,
    }));
    assert!(!stripped.to_string().contains("cache_control"));

    assert!(attribute_cache_miss(Some(10_000), 10_000, 9_500, false, false).is_none());
    let miss = attribute_cache_miss(
        Some(10_000),
        12_000,
        10_000 - CACHE_MISS_NOISE_FLOOR - 500,
        true,
        false,
    )
    .unwrap();
    assert_eq!(miss.cause, MissCause::PostRevision);

    let mut tracker = CacheUsageTracker::default();
    tracker.record_main("claude-sonnet-5", Some(1_000), 100, Some(800));
    tracker.record_main("claude-sonnet-5", Some(3_000), 200, Some(3_000));
    tracker.record_summary(5_000, 400);
    assert!((tracker.recent10_share().unwrap() - 0.95).abs() < 1e-9);
    assert_eq!(tracker.summary_input_total, 5_000);
    tracker.clear();
    assert!(tracker.recent10_share().is_none());
}

#[test]
fn stall_and_quiet_wins_safety_guards() {
    let mut monitor = StallMonitor::new();
    let read_call = ToolTurnCall {
        name: "read_file".to_string(),
        input: json!({ "path": "src/main.rs" }),
        result: json!("fn main() {}"),
        is_error: false,
    };
    assert_eq!(
        monitor.record_turn(std::slice::from_ref(&read_call)),
        StallVerdict::Continue
    );
    assert_eq!(
        monitor.record_turn(std::slice::from_ref(&read_call)),
        StallVerdict::Continue
    );
    assert!(matches!(
        monitor.record_turn(std::slice::from_ref(&read_call)),
        StallVerdict::InjectGuidance(_)
    ));
    assert_eq!(
        monitor.record_turn(std::slice::from_ref(&read_call)),
        StallVerdict::Continue
    );
    assert!(matches!(
        monitor.record_turn(std::slice::from_ref(&read_call)),
        StallVerdict::Stop(_)
    ));

    let mut mixed_monitor = StallMonitor::new();
    let failing_edit = |snippet: &str| ToolTurnCall {
        name: "edit".to_string(),
        input: json!({ "path": "src/a.rs", "old_text": snippet, "new_text": "x" }),
        result: json!("old_text not found"),
        is_error: true,
    };
    let ok_read = ToolTurnCall {
        name: "read_file".to_string(),
        input: json!({ "path": "src/a.rs" }),
        result: json!("different content each turn"),
        is_error: false,
    };
    assert_eq!(
        mixed_monitor.record_turn(&[failing_edit("s1"), ok_read.clone()]),
        StallVerdict::Continue
    );
    assert_eq!(
        mixed_monitor.record_turn(&[failing_edit("s2"), ok_read.clone()]),
        StallVerdict::Continue
    );
    assert!(matches!(
        mixed_monitor.record_turn(&[failing_edit("s3"), ok_read]),
        StallVerdict::InjectGuidance(_)
    ));

    let edit_only = vec![ToolOutcomeRecord {
        tool_name: "edit".to_string(),
        is_error: false,
        exit_code: None,
    }];
    let settled_fail = apply_no_quiet_wins("success", Some(&edit_only));
    assert_eq!(settled_fail.status, "failure");
    assert_eq!(
        settled_fail.critical_class.as_deref(),
        Some(NO_QUIET_WINS_CLASS)
    );
    assert_eq!(apply_no_quiet_wins("success", None).status, "failure");

    let edit_then_pass = vec![
        ToolOutcomeRecord {
            tool_name: "edit".to_string(),
            is_error: false,
            exit_code: None,
        },
        ToolOutcomeRecord {
            tool_name: "bash".to_string(),
            is_error: false,
            exit_code: Some(0),
        },
    ];
    assert_eq!(
        apply_no_quiet_wins("success", Some(&edit_then_pass)).status,
        "success"
    );

    let mut pt = PauseTurnTracker::new();
    for _ in 0..MAX_PAUSE_TURN_CONTINUATIONS {
        assert!(pt.record_pause_turn());
    }
    assert!(!pt.record_pause_turn());
    pt.record_client_tool_turn();
    assert!(pt.record_pause_turn());

    let mut tickets = TicketRunGuard::new();
    tickets.claim_verify_run("T-1").unwrap();
    assert!(tickets.claim_verify_run("T-1").is_err());
}

#[test]
fn tool_eligibility_decoding_validation_and_batch_planning() {
    assert!(session_omits_tool(
        "spawn_subagent",
        SessionToolScope {
            worldline_candidate: true,
            subagent_tools_visible: true,
        }
    ));
    assert!(!plan_turn_rejects_tool("read_file"));
    assert!(!plan_turn_rejects_tool("search_mcp_tools"));
    assert!(plan_turn_rejects_tool("bash"));
    assert!(read_only_rejects_tool("fetch"));
    assert!(mcp_discovery_declared(0, 1));

    let repaired = decode_tool_call_arguments(&json!(r#"{"path": "a,}",}"#), true, true).unwrap();
    assert_eq!(repaired.get("path").and_then(Value::as_str), Some("a,}"));
    assert_eq!(
        decode_tool_call_arguments(&json!(r#"{"path": "a",}"#), true, false).unwrap_err(),
        TOOL_CALL_ARGUMENT_ERROR
    );

    let mut props = BTreeMap::new();
    props.insert(
        "path".to_string(),
        ToolSchema {
            kind: SchemaType::String,
            min_length: Some(1),
            ..Default::default()
        },
    );
    let schema = ToolSchema {
        kind: SchemaType::Object,
        additional_properties: Some(false),
        required: vec!["path".to_string()],
        properties: props,
        ..Default::default()
    };
    assert!(validate_builtin_input("read_file", &json!({}), &schema).is_some());
    assert!(
        validate_builtin_input("read_file", &json!({ "path": "a.rs", "extra": 1 }), &schema)
            .is_some()
    );
    assert!(validate_builtin_input("read_file", &json!({ "path": "a.rs" }), &schema).is_none());

    assert!(
        provider_tool_admission_error(&[
            json!({ "type": "tool_use", "id": "1", "name": "read_file", "input": {} }),
            json!({ "type": "tool_use", "id": "1", "name": "read_file", "input": {} }),
        ])
        .is_some()
    );

    let calls = vec![
        ToolDispatchCall {
            id: "1".into(),
            name: "read_file".into(),
            input: json!({ "path": "a.rs" }),
        },
        ToolDispatchCall {
            id: "2".into(),
            name: "read_file".into(),
            input: json!({ "path": "b.rs" }),
        },
        ToolDispatchCall {
            id: "3".into(),
            name: "read_file".into(),
            input: json!({ "path": "a.rs" }),
        },
        ToolDispatchCall {
            id: "4".into(),
            name: "bash".into(),
            input: json!({ "command": "cargo test" }),
        },
        ToolDispatchCall {
            id: "5".into(),
            name: "bash".into(),
            input: json!({ "command": "cargo test" }),
        },
    ];
    let waves = plan_tool_waves(&calls).unwrap();
    assert_eq!(waves[0].len(), 3);
    assert_eq!(waves[0][2].duplicate_of, Some(0));
    assert!(waves[0][2].reuse_result);
    assert_eq!(waves[1][0].index, 3);
    assert_eq!(waves[2][0].duplicate_of, Some(3));
    assert!(!waves[2][0].reuse_result);
}
