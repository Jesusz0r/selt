//! Per-protocol request payload serializers for Anthropic, OpenAI, Codex, and Google.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::cache::{
    build_cached_prefix, count_anthropic_cache_markers, stamp_history_cache_with_budget,
    stamp_responses_cache_breakpoints,
};
use crate::cache_policy::CacheIdentity;
use crate::models::{
    ClaudeThinkingApi, EffortControl, EffortLevel, anthropic_web_search_tool_type,
    claude_budget_tokens, claude_thinking_api, include_encrypted_reasoning, is_o_series_model,
    opus45_composes_effort,
};
use crate::projection::WireMessage;
use crate::providers::{
    ProviderId, ProviderProtocol, model_leaf, model_looks_claude, model_looks_gemini,
    model_looks_openai,
};
use crate::session::MessageRole;

#[derive(Debug, Clone)]
pub struct TurnRequestParams<'a> {
    pub provider: ProviderId,
    pub protocol: ProviderProtocol,
    pub model: &'a str,
    pub system: &'a str,
    pub messages: &'a [WireMessage],
    pub tools: &'a [Value],
    pub max_tokens: u64,
    pub effort: EffortLevel,
    pub effort_control: EffortControl,
    pub session_id: &'a str,
    pub include_anthropic_web_search: bool,
    pub read_only: bool,
    pub cache_identity: Option<&'a CacheIdentity>,
    pub anthropic_cache_markers: bool,
    pub prompt_cache_key: bool,
    pub prompt_cache_options: bool,
    pub prompt_cache_breakpoints: bool,
}

/// Build the JSON request body tailored to `params.protocol`.
pub fn build_request_body(params: &TurnRequestParams<'_>) -> Value {
    match params.protocol {
        ProviderProtocol::AnthropicMessages => build_anthropic_body(params),
        ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
            build_responses_body(params)
        }
        ProviderProtocol::OpenAiCompletions => build_completions_body(params),
        ProviderProtocol::GoogleGenerate => build_google_body(params),
    }
}

fn sanitize_anthropic_content(role: MessageRole, content: &Value) -> Option<Value> {
    if role != MessageRole::Assistant {
        return Some(content.clone());
    }
    let Some(blocks) = content.as_array() else {
        return Some(content.clone());
    };
    let mut kept = Vec::with_capacity(blocks.len());
    let mut unsigned_thinking_texts: Vec<String> = Vec::new();
    for block in blocks {
        let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "thinking" {
            // Drop OpenAI Responses reasoning items (carrying `reasoning_id`) to prevent
            // cross-provider encrypted_content leakage into Anthropic `signature`.
            let is_openai_responses_reasoning = block
                .get("reasoning_id")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if is_openai_responses_reasoning {
                continue;
            }
            let has_sig = block
                .get("signature")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty());
            if has_sig {
                kept.push(block.clone());
            } else if let Some(text) = block
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                unsigned_thinking_texts.push(text.to_string());
            }
        } else {
            // Preserve signed thinking, redacted_thinking, text, tool_use, server blocks, etc.
            kept.push(block.clone());
        }
    }
    if kept.is_empty() {
        if unsigned_thinking_texts.is_empty() {
            return None;
        }
        kept.push(json!({
            "type": "text",
            "text": unsigned_thinking_texts.join("\n"),
        }));
    }
    Some(Value::Array(kept))
}

fn build_anthropic_body(params: &TurnRequestParams<'_>) -> Value {
    let raw_messages: Vec<Value> = params
        .messages
        .iter()
        .filter_map(|m| {
            let content = sanitize_anthropic_content(m.role, &m.content)?;
            Some(json!({
                "role": match m.role { MessageRole::User => "user", MessageRole::Assistant => "assistant" },
                "content": content,
            }))
        })
        .collect();
    let (system_blocks, mut tools_blocks) = if params.anthropic_cache_markers {
        let prefix = build_cached_prefix(params.system, params.tools);
        (prefix.system, prefix.tools)
    } else {
        (
            vec![json!({ "type": "text", "text": params.system })],
            params.tools.to_vec(),
        )
    };
    if params.include_anthropic_web_search && !params.read_only {
        tools_blocks.push(json!({
            "type": anthropic_web_search_tool_type(params.model),
            "name": "web_search",
            "max_uses": 5,
        }));
    }
    let messages = if params.anthropic_cache_markers {
        let used = count_anthropic_cache_markers(&system_blocks, &tools_blocks, &raw_messages);
        let remaining = 4usize.saturating_sub(used);
        if remaining > 0 {
            stamp_history_cache_with_budget(&raw_messages, remaining)
        } else {
            raw_messages
        }
    } else {
        raw_messages
    };

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(params.model));
    obj.insert("max_tokens".into(), json!(params.max_tokens));
    obj.insert("stream".into(), json!(true));
    obj.insert("system".into(), Value::Array(system_blocks));
    obj.insert("tools".into(), Value::Array(tools_blocks));
    obj.insert("messages".into(), Value::Array(messages));
    if params.effort_control == EffortControl::Explicit {
        let wire_effort = if params.effort == EffortLevel::Minimal {
            "low"
        } else {
            params.effort.as_str()
        };
        match claude_thinking_api(params.model) {
            ClaudeThinkingApi::Adaptive => {
                if params.effort == EffortLevel::Off {
                    obj.insert("thinking".into(), json!({ "type": "disabled" }));
                } else {
                    obj.insert(
                        "thinking".into(),
                        json!({ "type": "adaptive", "display": "summarized" }),
                    );
                    obj.insert("output_config".into(), json!({ "effort": wire_effort }));
                }
            }
            ClaudeThinkingApi::Budget => {
                if let Some(budget) = claude_budget_tokens(params.effort) {
                    let effective_max_tokens = params.max_tokens.max(budget.saturating_add(4_096));
                    obj.insert("max_tokens".into(), json!(effective_max_tokens));
                    obj.insert(
                        "thinking".into(),
                        json!({ "type": "enabled", "budget_tokens": budget }),
                    );
                    if opus45_composes_effort(params.model) {
                        let opus45_effort = match params.effort {
                            EffortLevel::Minimal => "low",
                            EffortLevel::XHigh | EffortLevel::Max => "high",
                            other => other.as_str(),
                        };
                        obj.insert("output_config".into(), json!({ "effort": opus45_effort }));
                    }
                }
            }
            ClaudeThinkingApi::None => {}
        }
    }
    Value::Object(obj)
}

fn extract_base64_image(block: &Value) -> Option<(&str, &str)> {
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return None;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    let data = source
        .get("data")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    Some((media_type, data))
}

fn extract_tool_result_images(block: &Value) -> Vec<(&str, &str)> {
    let Some(arr) = block.get("content").and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        .filter_map(extract_base64_image)
        .collect()
}

fn flush_responses_texts(input: &mut Vec<Value>, role: &str, pending: &mut Vec<Value>) {
    if !pending.is_empty() {
        let content = std::mem::take(pending);
        input.push(json!({ "role": role, "content": content }));
    }
}

fn build_responses_body(params: &TurnRequestParams<'_>) -> Value {
    let use_developer_item = matches!(
        params.provider,
        ProviderId::OpenAi | ProviderId::OpenAiCodex
    ) || params.protocol == ProviderProtocol::OpenAiCodexResponses
        || (params.provider == ProviderId::OpenRouter && params.prompt_cache_breakpoints);
    let mut input = Vec::new();
    if use_developer_item {
        input.push(json!({
            "role": "developer",
            "content": [{ "type": "input_text", "text": params.system }],
        }));
    }

    for m in params.messages {
        let (role, text_type) = match m.role {
            MessageRole::User => ("user", "input_text"),
            MessageRole::Assistant => ("assistant", "output_text"),
        };
        match &m.content {
            Value::String(text) => input.push(json!({
                "role": role,
                "content": [{ "type": text_type, "text": text }],
            })),
            Value::Array(blocks) => {
                let mut pending_texts = Vec::new();
                for block in blocks {
                    let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match ty {
                        "thinking" => {
                            // Only replay thinking blocks carrying OpenAI Responses provenance (`reasoning_id`)
                            // so Anthropic/Google thinking signatures never leak into Responses `reasoning` items.
                            if role == "assistant"
                                && let Some(encrypted) = block
                                    .get("signature")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                && let Some(id) = block
                                    .get("reasoning_id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                            {
                                flush_responses_texts(&mut input, role, &mut pending_texts);
                                let summary_text =
                                    block.get("thinking").and_then(Value::as_str).unwrap_or("");
                                let summary = if summary_text.is_empty() {
                                    Vec::new()
                                } else {
                                    vec![json!({ "type": "summary_text", "text": summary_text })]
                                };
                                let mut reasoning = serde_json::Map::new();
                                reasoning.insert("type".into(), json!("reasoning"));
                                reasoning.insert("id".into(), json!(id));
                                reasoning.insert("encrypted_content".into(), json!(encrypted));
                                reasoning.insert("summary".into(), Value::Array(summary));
                                input.push(Value::Object(reasoning));
                            }
                        }
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                pending_texts.push(json!({ "type": text_type, "text": t }));
                            }
                        }
                        "image" => {
                            if role == "user"
                                && let Some((media_type, data)) = extract_base64_image(block)
                            {
                                pending_texts.push(json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{media_type};base64,{data}"),
                                }));
                            }
                        }
                        "tool_use" => {
                            flush_responses_texts(&mut input, role, &mut pending_texts);
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let args = block
                                .get("input")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".to_string());
                            input.push(json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": name,
                                "arguments": args,
                            }));
                        }
                        "tool_result" => {
                            flush_responses_texts(&mut input, role, &mut pending_texts);
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": id,
                                "output": tool_result_string(block),
                            }));
                            for (media_type, data) in extract_tool_result_images(block) {
                                pending_texts.push(json!({
                                    "type": "input_image",
                                    "image_url": format!("data:{media_type};base64,{data}"),
                                }));
                            }
                        }
                        _ => {}
                    }
                }
                flush_responses_texts(&mut input, role, &mut pending_texts);
            }
            other => input.push(json!({ "role": role, "content": other })),
        }
    }

    let stamped_breakpoints = if params.prompt_cache_breakpoints {
        stamp_responses_cache_breakpoints(&mut input, 4)
    } else {
        0
    };

    let tools: Vec<Value> = params
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "name": t.get("name").cloned().unwrap_or(Value::Null),
                "description": t.get("description").cloned().unwrap_or(json!("")),
                "parameters": t.get("input_schema").cloned().unwrap_or(json!({ "type": "object" })),
                "strict": false,
            })
        })
        .collect();

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(params.model));
    obj.insert("stream".into(), json!(true));
    obj.insert("store".into(), json!(false));
    obj.insert("input".into(), Value::Array(input));
    if !tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools));
        obj.insert("tool_choice".into(), json!("auto"));
        obj.insert("parallel_tool_calls".into(), json!(true));
    }
    let reasoning_disabled =
        params.effort_control == EffortControl::Explicit && params.effort == EffortLevel::Off;
    if include_encrypted_reasoning(params.provider, params.model) && !reasoning_disabled {
        obj.insert("include".into(), json!(["reasoning.encrypted_content"]));
    }
    if params.protocol == ProviderProtocol::OpenAiCodexResponses {
        obj.insert("instructions".into(), json!("See developer prompt."));
    } else if !use_developer_item {
        obj.insert("instructions".into(), json!(params.system));
    }
    if params.protocol != ProviderProtocol::OpenAiCodexResponses && params.max_tokens > 0 {
        obj.insert("max_output_tokens".into(), json!(params.max_tokens));
    }
    if params.prompt_cache_key {
        let key = params
            .cache_identity
            .map(|c| c.key.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| (!params.session_id.is_empty()).then_some(params.session_id));
        if let Some(k) = key {
            obj.insert("prompt_cache_key".into(), json!(k));
        }
    }
    if params.prompt_cache_options && params.prompt_cache_breakpoints && stamped_breakpoints > 0 {
        obj.insert("prompt_cache_options".into(), json!({ "mode": "explicit" }));
    }
    if params.effort_control == EffortControl::Explicit {
        if params.effort == EffortLevel::Off {
            obj.insert("reasoning".into(), json!({ "effort": "none" }));
        } else {
            obj.insert(
                "reasoning".into(),
                json!({ "effort": params.effort.as_str(), "summary": "auto" }),
            );
        }
    }
    Value::Object(obj)
}

fn is_tool_result_user_msg(msg: &WireMessage) -> bool {
    msg.role == MessageRole::User
        && msg.content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
        })
}

fn is_recovery_nudge_user_msg(msg: &WireMessage) -> bool {
    msg.role == MessageRole::User
        && msg
            .content
            .as_str()
            .is_some_and(|s| s.starts_with(crate::engine_compaction::RECOVERY_NUDGE_PREFIX))
}

fn is_inbox_user_msg(msg: &WireMessage) -> bool {
    msg.role == MessageRole::User
        && msg
            .content
            .as_str()
            .is_some_and(selt_shared::session_inbox::is_session_inbox_prompt_text)
}

fn is_mid_turn_inbox_user_msg(messages: &[WireMessage], idx: usize) -> bool {
    if !is_inbox_user_msg(&messages[idx]) {
        return false;
    }
    let mut prev = idx;
    while prev > 0 {
        prev -= 1;
        let msg = &messages[prev];
        if is_recovery_nudge_user_msg(msg) || is_inbox_user_msg(msg) {
            continue;
        }
        return is_tool_result_user_msg(msg);
    }
    false
}

fn completions_accepts_reasoning_content(provider: ProviderId, model: &str) -> bool {
    if !matches!(
        provider,
        ProviderId::AlibabaCodingPlan
            | ProviderId::OpenCodeGo
            | ProviderId::OpenCodeZen
            | ProviderId::OpenRouter
    ) {
        return false;
    }
    let leaf = model_leaf(model).to_ascii_lowercase();
    if model_looks_openai(&leaf) || model_looks_gemini(&leaf) || model_looks_claude(&leaf) {
        return false;
    }
    leaf.contains("deepseek")
        || leaf.contains("glm")
        || leaf.contains("kimi")
        || leaf.contains("minimax")
        || leaf.contains("qwen")
        || leaf.contains("qwq")
}

fn build_completions_body(params: &TurnRequestParams<'_>) -> Value {
    let is_mistral = params.provider == ProviderId::Mistral;
    let allow_reasoning_content =
        completions_accepts_reasoning_content(params.provider, params.model);
    let latest_user_prompt_idx = params.messages.iter().enumerate().rposition(|(idx, m)| {
        m.role == MessageRole::User
            && !is_tool_result_user_msg(m)
            && !is_recovery_nudge_user_msg(m)
            && !is_mid_turn_inbox_user_msg(params.messages, idx)
    });
    let mut messages = vec![json!({ "role": "system", "content": params.system })];
    for (msg_idx, m) in params.messages.iter().enumerate() {
        let role = match m.role {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
        };
        let keep_reasoning = latest_user_prompt_idx.is_none_or(|prompt_idx| msg_idx > prompt_idx);
        match &m.content {
            Value::String(s) => messages.push(json!({ "role": role, "content": s })),
            Value::Array(blocks) => {
                let mut text_parts = Vec::new();
                let mut image_parts = Vec::new();
                let mut reasoning_parts = Vec::new();
                let mut tool_calls = Vec::new();
                let mut tool_results = Vec::new();
                for block in blocks {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            if role == "assistant"
                                && (allow_reasoning_content || is_mistral)
                                && keep_reasoning
                                && let Some(t) = block.get("thinking").and_then(Value::as_str)
                                && !t.is_empty()
                            {
                                reasoning_parts.push(t.to_string());
                            }
                        }
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                text_parts.push(t.to_string());
                            }
                        }
                        "image" => {
                            if role == "user"
                                && let Some((media_type, data)) = extract_base64_image(block)
                            {
                                image_parts.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{media_type};base64,{data}"),
                                    },
                                }));
                            }
                        }
                        "tool_use" => {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let args = block
                                .get("input")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".to_string());
                            let mut tc = json!({
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": args },
                            });
                            if let Some(sig) = block
                                .get("thought_signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                tc["extra_content"] = json!({
                                    "google": { "thought_signature": sig }
                                });
                            }
                            tool_calls.push(tc);
                        }
                        "tool_result" => {
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            tool_results.push(json!({
                                "role": "tool",
                                "tool_call_id": id,
                                "content": tool_result_string(block),
                            }));
                            for (media_type, data) in extract_tool_result_images(block) {
                                image_parts.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("data:{media_type};base64,{data}"),
                                    },
                                }));
                            }
                        }
                        _ => {}
                    }
                }
                if !tool_results.is_empty() {
                    messages.extend(tool_results);
                    if !image_parts.is_empty() {
                        let mut parts = Vec::with_capacity(image_parts.len() + 1);
                        if !text_parts.is_empty() {
                            parts.push(json!({ "type": "text", "text": text_parts.join("\n") }));
                        }
                        parts.extend(image_parts);
                        messages.push(json!({ "role": role, "content": parts }));
                    } else if !text_parts.is_empty() {
                        messages.push(json!({
                            "role": role,
                            "content": text_parts.join("\n"),
                        }));
                    }
                } else if !image_parts.is_empty() {
                    let mut parts = Vec::with_capacity(image_parts.len() + 1);
                    if !text_parts.is_empty() {
                        parts.push(json!({ "type": "text", "text": text_parts.join("\n") }));
                    }
                    parts.extend(image_parts);
                    messages.push(json!({ "role": role, "content": parts }));
                } else {
                    if role == "assistant"
                        && text_parts.is_empty()
                        && tool_calls.is_empty()
                        && reasoning_parts.is_empty()
                    {
                        continue;
                    }
                    let content = if is_mistral && role == "assistant" {
                        if !reasoning_parts.is_empty() {
                            let mut parts = Vec::with_capacity(2);
                            parts.push(json!({
                                "type": "thinking",
                                "thinking": [{ "type": "text", "text": reasoning_parts.join("\n") }],
                            }));
                            if !text_parts.is_empty() {
                                parts
                                    .push(json!({ "type": "text", "text": text_parts.join("\n") }));
                            }
                            Value::Array(parts)
                        } else if text_parts.is_empty() {
                            json!("")
                        } else {
                            json!(text_parts.join("\n"))
                        }
                    } else if text_parts.is_empty() {
                        Value::Null
                    } else {
                        json!(text_parts.join("\n"))
                    };
                    let mut msg = json!({
                        "role": role,
                        "content": content,
                    });
                    if !is_mistral && !reasoning_parts.is_empty() {
                        msg["reasoning_content"] = json!(reasoning_parts.join("\n"));
                    }
                    if !tool_calls.is_empty() {
                        msg["tool_calls"] = Value::Array(tool_calls);
                    }
                    messages.push(msg);
                }
            }
            other => messages.push(json!({ "role": role, "content": other })),
        }
    }

    let tools: Vec<Value> = params
        .tools
        .iter()
        .map(|t| {
            json!({
                "type": "function",
                "function": {
                    "name": t.get("name").cloned().unwrap_or(Value::Null),
                    "description": t.get("description").cloned().unwrap_or(json!("")),
                    "parameters": t.get("input_schema").cloned().unwrap_or(json!({ "type": "object" })),
                }
            })
        })
        .collect();

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(params.model));
    obj.insert("stream".into(), json!(true));
    obj.insert("stream_options".into(), json!({ "include_usage": true }));
    obj.insert("messages".into(), Value::Array(messages));
    if params.max_tokens > 0 {
        if is_o_series_model(params.model) {
            obj.insert("max_completion_tokens".into(), json!(params.max_tokens));
        } else {
            obj.insert("max_tokens".into(), json!(params.max_tokens));
        }
    }
    if !tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools));
    }
    if params.prompt_cache_key {
        let key = params
            .cache_identity
            .map(|c| c.key.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| (!params.session_id.is_empty()).then_some(params.session_id));
        if let Some(k) = key {
            obj.insert("prompt_cache_key".into(), json!(k));
        }
    }
    if params.provider == ProviderId::OpenRouter {
        let session_key = params
            .cache_identity
            .map(|c| c.key.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| (!params.session_id.is_empty()).then_some(params.session_id));
        if let Some(sk) = session_key {
            obj.insert("session_id".into(), json!(sk));
        }
    }
    if params.effort_control == EffortControl::Explicit {
        if params.provider == ProviderId::AlibabaCodingPlan {
            obj.insert(
                "enable_thinking".into(),
                json!(params.effort != EffortLevel::Off),
            );
        } else if params.provider == ProviderId::Mistral {
            let wire = if params.effort == EffortLevel::Off {
                "none"
            } else {
                params.effort.as_str()
            };
            obj.insert("reasoning_effort".into(), json!(wire));
        } else if params.effort != EffortLevel::Off {
            if params.provider == ProviderId::Google {
                obj.insert(
                    "google".into(),
                    json!({
                        "thinking_config": {
                            "thinking_level": params.effort.as_str(),
                            "include_thoughts": true,
                        }
                    }),
                );
            } else {
                obj.insert("reasoning_effort".into(), json!(params.effort.as_str()));
            }
        }
    }
    Value::Object(obj)
}

fn build_google_body(params: &TurnRequestParams<'_>) -> Value {
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();
    let mut contents: Vec<Value> = Vec::new();
    for m in params.messages {
        let role = match m.role {
            MessageRole::User => "user",
            MessageRole::Assistant => "model",
        };
        let mut parts = Vec::new();
        match &m.content {
            Value::String(s) => parts.push(json!({ "text": s })),
            Value::Array(blocks) => {
                for b in blocks {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "thinking" => {
                            if role == "model" {
                                let text = b.get("thinking").and_then(Value::as_str).unwrap_or("");
                                let sig = b.get("signature").and_then(Value::as_str);
                                if !text.is_empty() || sig.is_some() {
                                    let mut p = json!({ "thought": true, "text": text });
                                    if let Some(s) = sig.filter(|s| !s.is_empty()) {
                                        p["thoughtSignature"] = json!(s);
                                    }
                                    parts.push(p);
                                }
                            }
                        }
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                parts.push(json!({ "text": t }));
                            }
                        }
                        "image" => {
                            if let Some((media_type, data)) = extract_base64_image(b) {
                                parts.push(json!({
                                    "inlineData": {
                                        "mimeType": media_type,
                                        "data": data,
                                    }
                                }));
                            }
                        }
                        "tool_use" => {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                            call_names.insert(id.to_string(), name.to_string());
                            let mut fc = json!({
                                "name": name,
                                "args": b.get("input").cloned().unwrap_or(json!({})),
                            });
                            if !id.is_empty() {
                                fc["id"] = json!(id);
                            }
                            let mut part = json!({ "functionCall": fc });
                            if let Some(sig) = b
                                .get("thought_signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
                                part["thoughtSignature"] = json!(sig);
                            }
                            parts.push(part);
                        }
                        "tool_result" => {
                            let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                            let name = call_names
                                .get(id)
                                .cloned()
                                .unwrap_or_else(|| "tool".to_string());
                            let mut fr = json!({
                                "name": name,
                                "response": { "output": tool_result_string(b) },
                            });
                            if !id.is_empty() {
                                fr["id"] = json!(id);
                            }
                            parts.push(json!({ "functionResponse": fr }));
                            for (media_type, data) in extract_tool_result_images(b) {
                                parts.push(json!({
                                    "inlineData": {
                                        "mimeType": media_type,
                                        "data": data,
                                    }
                                }));
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            let merged = if let Some(last) = contents.last_mut()
                && last.get("role").and_then(Value::as_str) == Some(role)
                && let Some(existing) = last.get_mut("parts").and_then(Value::as_array_mut)
            {
                existing.append(&mut parts);
                true
            } else {
                false
            };
            if !merged {
                contents.push(json!({ "role": role, "parts": parts }));
            }
        }
    }

    let decls: Vec<Value> = params
        .tools
        .iter()
        .map(|t| {
            json!({
                "name": t.get("name").cloned().unwrap_or(Value::Null),
                "description": t.get("description").cloned().unwrap_or(json!("")),
                "parameters": t.get("input_schema").cloned().unwrap_or(json!({ "type": "object" })),
            })
        })
        .collect();

    let mut gen_cfg = serde_json::Map::new();
    gen_cfg.insert(
        "maxOutputTokens".into(),
        json!(params.max_tokens.min(65_536)),
    );
    if params.effort_control == EffortControl::Explicit && params.effort != EffortLevel::Off {
        gen_cfg.insert(
            "thinkingConfig".into(),
            json!({
                "thinkingLevel": params.effort.as_str(),
                "includeThoughts": true,
            }),
        );
    }

    let mut obj = serde_json::Map::new();
    obj.insert(
        "systemInstruction".into(),
        json!({ "parts": [{ "text": params.system }] }),
    );
    obj.insert("contents".into(), Value::Array(contents));
    if !decls.is_empty() {
        obj.insert("tools".into(), json!([{ "functionDeclarations": decls }]));
    }
    obj.insert("generationConfig".into(), Value::Object(gen_cfg));
    Value::Object(obj)
}

fn tool_result_string(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn anthropic_request_appends_server_web_search_after_cached_client_tools() {
        let client_tool = json!({
            "name": "read_file",
            "description": "Read a file",
            "input_schema": { "type": "object" },
        });
        let tools = vec![client_tool];
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];

        let with_search = build_request_body(&TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-sonnet-5",
            system: "sys",
            messages: &msgs,
            tools: &tools,
            max_tokens: 4096,
            effort: EffortLevel::High,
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
        let arr = with_search["tools"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], "read_file");
        assert_eq!(arr[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(arr[1]["type"], "web_search_20260209");
        assert_eq!(arr[1]["name"], "web_search");
        assert_eq!(arr[1]["max_uses"], 5);
        assert!(arr[1].get("cache_control").is_none());
        assert_eq!(with_search["thinking"]["type"], "adaptive");
        assert_eq!(with_search["thinking"]["display"], "summarized");

        let without_search = build_request_body(&TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-sonnet-5",
            system: "sys",
            messages: &msgs,
            tools: &tools,
            max_tokens: 4096,
            effort: EffortLevel::High,
            effort_control: EffortControl::Explicit,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: true,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        assert_eq!(without_search["tools"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn anthropic_budget_enforces_max_tokens_and_clamps_opus45_effort() {
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let base = TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-opus-4-5",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 4_096,
            effort: EffortLevel::XHigh,
            effort_control: EffortControl::Explicit,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        };
        let xhigh = build_request_body(&base);
        assert_eq!(xhigh["thinking"]["budget_tokens"], 16_384);
        assert_eq!(xhigh["max_tokens"], 16_384 + 4_096);
        assert_eq!(xhigh["output_config"]["effort"], "high");

        let mut max_params = base.clone();
        max_params.effort = EffortLevel::Max;
        let max_body = build_request_body(&max_params);
        assert_eq!(max_body["output_config"]["effort"], "high");
    }

    #[test]
    fn per_protocol_thinking_handling_matches_wire_contracts() {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("prompt 1"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "old unsigned" },
                    { "type": "thinking", "thinking": "signed", "signature": "sig_1" },
                    { "type": "thinking", "thinking": "oai", "signature": "enc_oai_1", "reasoning_id": "rs_1" },
                    { "type": "redacted_thinking", "data": "enc_redacted" },
                    { "type": "text", "text": "answer 1" },
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!("prompt 2"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "only unsigned" },
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!("prompt 3"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "active tool thought" },
                    { "type": "tool_use", "id": "tc_1", "name": "read_file", "input": {} },
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "tc_1", "content": "ok" },
                    { "type": "text", "text": "[meter]" },
                ]),
            },
        ];

        // Anthropic: keeps signed + redacted_thinking, drops unsigned unless message would be empty.
        let anth = build_request_body(&TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-sonnet-5",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 4096,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        let a1 = anth["messages"][1]["content"].as_array().unwrap();
        assert_eq!(a1.len(), 3);
        assert_eq!(a1[0]["type"], "thinking");
        assert_eq!(a1[0]["signature"], "sig_1");
        assert_eq!(a1[1]["type"], "redacted_thinking");
        assert_eq!(a1[2]["type"], "text");
        let a3 = anth["messages"][3]["content"].as_array().unwrap();
        assert_eq!(a3.len(), 1);
        assert_eq!(a3[0]["type"], "text");
        assert_eq!(a3[0]["text"], "only unsigned");

        // OpenAI Responses: keeps only reasoning_id-backed thinking as reasoning, drops Anthropic signatures and unsigned.
        let resp = build_request_body(&TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 4096,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        let resp_str = resp["input"].to_string();
        assert!(resp_str.contains("enc_oai_1"));
        assert!(resp_str.contains("rs_1"));
        assert!(!resp_str.contains("sig_1"));
        assert!(!resp_str.contains("only unsigned"));
        assert!(!resp_str.contains("old unsigned"));

        // OpenAI Completions: emits reasoning_content only after latest non-tool-result user prompt
        // and omits empty assistant messages (prompt 2's thinking-only assistant is dropped).
        let comp = build_request_body(&TurnRequestParams {
            provider: ProviderId::OpenCodeGo,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "glm-5.4",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 4096,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        let cmsgs = comp["messages"].as_array().unwrap();
        // Earlier assistant message omits reasoning_content.
        assert!(cmsgs[2].get("reasoning_content").is_none());
        // Empty thinking-only assistant message after prompt 2 was omitted, so cmsgs[4] is prompt 3.
        assert_eq!(cmsgs[4]["role"], "user");
        assert_eq!(cmsgs[4]["content"], "prompt 3");
        // Active trailing tool-call assistant message preserves reasoning_content.
        assert_eq!(cmsgs[5]["reasoning_content"], "active tool thought");
    }

    #[test]
    fn gemini_completions_emits_top_level_google_thinking_config() {
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let body = build_request_body(&TurnRequestParams {
            provider: ProviderId::Google,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "gemini-4-neon",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 2048,
            effort: EffortLevel::XHigh,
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
        assert!(body.get("extra_body").is_none());
        assert_eq!(body["google"]["thinking_config"]["thinking_level"], "xhigh");
        assert_eq!(body["google"]["thinking_config"]["include_thoughts"], true);
    }

    #[test]
    fn anthropic_fourth_breakpoint_and_openrouter_developer_breakpoints_and_include_gating() {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("turn 1"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "tool_use", "id": "t1", "name": "read_file", "input": {} }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "t1", "content": "res1" }
                ]),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "text", "text": "done 1" }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!("<working-set>\nopen: a.rs\n</working-set>"),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!("turn 2"),
            },
        ];
        let tools = vec![json!({
            "name": "read_file",
            "description": "Read",
            "input_schema": { "type": "object" },
        })];
        let anth = build_request_body(&TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-sonnet-5",
            system: "sys",
            messages: &msgs,
            tools: &tools,
            max_tokens: 4096,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::Explicit,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: true,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        assert_eq!(
            count_anthropic_cache_markers(
                anth["system"].as_array().unwrap(),
                anth["tools"].as_array().unwrap(),
                anth["messages"].as_array().unwrap(),
            ),
            4
        );
        // Penultimate durable turn (idx 2 tool_result, skipping overlay at idx 4) and newest (idx 5) are stamped.
        assert!(
            anth["messages"][2]["content"][0]
                .get("cache_control")
                .is_some()
        );
        assert!(anth["messages"][4]["content"].is_string());
        assert!(
            anth["messages"][5]["content"][0]
                .get("cache_control")
                .is_some()
        );

        // OpenRouter Responses with breakpoints uses developer item and stamps function_call_output too.
        let or_claude = build_request_body(&TurnRequestParams {
            provider: ProviderId::OpenRouter,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "anthropic/claude-sonnet-5",
            system: "zone1 system",
            messages: &msgs[..3],
            tools: &[],
            max_tokens: 4096,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::Explicit,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: true,
            prompt_cache_options: false,
            prompt_cache_breakpoints: true,
        });
        assert!(or_claude.get("instructions").is_none());
        assert!(or_claude.get("include").is_none());
        let input = or_claude["input"].as_array().unwrap();
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(
            input[0]["content"][0]["prompt_cache_breakpoint"],
            json!({ "mode": "explicit" })
        );
        assert_eq!(input.last().unwrap()["type"], "function_call_output");
        assert!(
            input
                .last()
                .unwrap()
                .get("prompt_cache_breakpoint")
                .is_none()
        );
        assert_eq!(
            input.last().unwrap()["output"],
            json!([{
                "type": "input_text",
                "text": "res1",
                "prompt_cache_breakpoint": { "mode": "explicit" }
            }])
        );

        // OpenAI Responses with EffortLevel::Off omits include: ["reasoning.encrypted_content"].
        let off_body = build_request_body(&TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-6-sol",
            system: "sys",
            messages: &msgs[..1],
            tools: &[],
            max_tokens: 4096,
            effort: EffortLevel::Off,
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
        assert!(off_body.get("include").is_none());
    }

    #[test]
    fn completions_gates_reasoning_content_to_deepseek_dialect_and_excludes_google_openai_copilot()
    {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("run tool"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "internal plan" },
                    { "type": "tool_use", "id": "tc_1", "name": "read_file", "input": {} },
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "tc_1", "content": "ok" },
                ]),
            },
        ];

        for (provider, model) in [
            (ProviderId::Google, "gemini-4-neon"),
            (ProviderId::GithubCopilot, "gpt-6.1-terra"),
            (ProviderId::GithubCopilot, "deepseek-r1"),
            (ProviderId::OpenAi, "gpt-4o"),
            (ProviderId::OpenRouter, "openai/gpt-5.4"),
            (ProviderId::OpenRouter, "google/gemini-3-pro"),
            (ProviderId::OpenRouter, "anthropic/claude-sonnet-5"),
        ] {
            let body = build_request_body(&TurnRequestParams {
                provider,
                protocol: ProviderProtocol::OpenAiCompletions,
                model,
                system: "sys",
                messages: &msgs,
                tools: &[],
                max_tokens: 2048,
                effort: EffortLevel::Medium,
                effort_control: EffortControl::ProviderDefault,
                session_id: "s1",
                include_anthropic_web_search: false,
                read_only: false,
                cache_identity: None,
                anthropic_cache_markers: false,
                prompt_cache_key: false,
                prompt_cache_options: false,
                prompt_cache_breakpoints: false,
            });
            assert!(
                body["messages"][2].get("reasoning_content").is_none(),
                "must NOT emit reasoning_content for {:?}/{}",
                provider,
                model
            );
        }

        for (provider, model) in [
            (ProviderId::OpenCodeGo, "glm-5.4"),
            (ProviderId::OpenCodeZen, "kimi-k2-thinking"),
            (ProviderId::OpenRouter, "deepseek/deepseek-r1"),
            (ProviderId::OpenRouter, "qwen/qwen3-235b-thinking"),
        ] {
            let body = build_request_body(&TurnRequestParams {
                provider,
                protocol: ProviderProtocol::OpenAiCompletions,
                model,
                system: "sys",
                messages: &msgs,
                tools: &[],
                max_tokens: 2048,
                effort: EffortLevel::Medium,
                effort_control: EffortControl::ProviderDefault,
                session_id: "s1",
                include_anthropic_web_search: false,
                read_only: false,
                cache_identity: None,
                anthropic_cache_markers: false,
                prompt_cache_key: false,
                prompt_cache_options: false,
                prompt_cache_breakpoints: false,
            });
            assert_eq!(
                body["messages"][2]["reasoning_content"],
                json!("internal plan"),
                "must emit reasoning_content for {:?}/{}",
                provider,
                model
            );
        }
    }

    #[test]
    fn responses_never_emits_orphaned_explicit_prompt_cache_options() {
        let msgs = vec![WireMessage {
            role: MessageRole::User,
            content: json!("hi"),
        }];
        let base = TurnRequestParams {
            provider: ProviderId::OpenAi,
            protocol: ProviderProtocol::OpenAiResponses,
            model: "gpt-5.6-sol",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: true,
            prompt_cache_breakpoints: false,
        };
        let without_bp = build_request_body(&base);
        assert!(without_bp.get("prompt_cache_options").is_none());

        let with_bp = build_request_body(&TurnRequestParams {
            prompt_cache_breakpoints: true,
            ..base.clone()
        });
        assert_eq!(with_bp["prompt_cache_options"]["mode"], "explicit");

        // Even with both flags enabled, if 0 breakpoints were actually stamped, omit options.
        let empty_msgs: Vec<WireMessage> = Vec::new();
        let nothing_stampable = build_request_body(&TurnRequestParams {
            system: "",
            messages: &empty_msgs,
            prompt_cache_breakpoints: true,
            ..base
        });
        assert!(nothing_stampable.get("prompt_cache_options").is_none());
    }

    #[test]
    fn anthropic_omits_empty_assistant_messages_after_sanitization() {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("hi"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "", "signature": "enc_oai", "reasoning_id": "rs_only" }
                ]),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!("next"),
            },
        ];
        let body = build_request_body(&TurnRequestParams {
            provider: ProviderId::Anthropic,
            protocol: ProviderProtocol::AnthropicMessages,
            model: "claude-sonnet-5",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
            effort: EffortLevel::Medium,
            effort_control: EffortControl::ProviderDefault,
            session_id: "s1",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: false,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        let arr = body["messages"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["role"], "user");
        assert_eq!(arr[1]["role"], "user");
    }

    #[test]
    fn completions_recovery_nudge_preserves_prior_reasoning_content_and_prefix() {
        let base_msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("Fix bug"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "Step-by-step analysis" },
                    { "type": "tool_use", "id": "call_1", "name": "edit", "input": { "path": "a.rs" } }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "call_1", "content": "ok" },
                    { "type": "text", "text": "[meter] turn 1" }
                ]),
            },
        ];
        let build = |messages: &[WireMessage]| {
            build_request_body(&TurnRequestParams {
                provider: ProviderId::OpenCodeGo,
                protocol: ProviderProtocol::OpenAiCompletions,
                model: "deepseek-v4.1-flash",
                system: "sys",
                messages,
                tools: &[],
                max_tokens: 1024,
                effort: EffortLevel::Medium,
                effort_control: EffortControl::ProviderDefault,
                session_id: "s1",
                include_anthropic_web_search: false,
                read_only: false,
                cache_identity: None,
                anthropic_cache_markers: false,
                prompt_cache_key: false,
                prompt_cache_options: false,
                prompt_cache_breakpoints: false,
            })
        };

        let before = build(&base_msgs);
        let before_arr = before["messages"].as_array().unwrap();

        let mut with_recovery_msgs = base_msgs.clone();
        with_recovery_msgs.push(WireMessage {
            role: MessageRole::User,
            content: Value::String(format!(
                "{}File edits require a passing bash check.",
                crate::engine_compaction::RECOVERY_NUDGE_PREFIX
            )),
        });
        let with_recovery = build(&with_recovery_msgs);
        let recovery_arr = with_recovery["messages"].as_array().unwrap();
        assert_eq!(&recovery_arr[..before_arr.len()], before_arr.as_slice());
        assert_eq!(
            recovery_arr[2]["reasoning_content"],
            "Step-by-step analysis"
        );

        let mut next_user_msgs = base_msgs;
        next_user_msgs.push(WireMessage {
            role: MessageRole::User,
            content: json!("Now do step 2"),
        });
        let next_user = build(&next_user_msgs);
        let next_arr = next_user["messages"].as_array().unwrap();
        assert!(next_arr[2].get("reasoning_content").is_none());
    }

    #[test]
    fn completions_mid_turn_inbox_preserves_tool_chain_reasoning_and_clears_after_text_turn() {
        let base_msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("Fix bug"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "Step-by-step analysis" },
                    { "type": "tool_use", "id": "call_1", "name": "edit", "input": { "path": "a.rs" } }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "call_1", "content": "ok" },
                    { "type": "text", "text": "[meter] turn 1" }
                ]),
            },
        ];
        let build = |messages: &[WireMessage]| {
            build_request_body(&TurnRequestParams {
                provider: ProviderId::OpenCodeGo,
                protocol: ProviderProtocol::OpenAiCompletions,
                model: "deepseek-v4.1-flash",
                system: "sys",
                messages,
                tools: &[],
                max_tokens: 1024,
                effort: EffortLevel::Medium,
                effort_control: EffortControl::ProviderDefault,
                session_id: "s1",
                include_anthropic_web_search: false,
                read_only: false,
                cache_identity: None,
                anthropic_cache_markers: false,
                prompt_cache_key: false,
                prompt_cache_options: false,
                prompt_cache_breakpoints: false,
            })
        };

        let before = build(&base_msgs);
        let before_arr = before["messages"].as_array().unwrap();

        let mut with_board_note = base_msgs.clone();
        with_board_note.push(WireMessage {
            role: MessageRole::User,
            content: json!("[Plan Board note: \"api\" | from=\"term-2\" | session=s2 | terminal=term-2]\nUse camelCase"),
        });
        let board_arr = build(&with_board_note)["messages"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(&board_arr[..before_arr.len()], before_arr.as_slice());
        assert_eq!(board_arr[2]["reasoning_content"], "Step-by-step analysis");

        let mut chained = base_msgs;
        chained.push(WireMessage {
            role: MessageRole::User,
            content: Value::String(format!(
                "{}Run tests.",
                crate::engine_compaction::RECOVERY_NUDGE_PREFIX
            )),
        });
        chained.push(WireMessage {
            role: MessageRole::User,
            content: json!(
                "[Message from session \"Peer\" | session=s2 | terminal=term-2]\nSchema updated"
            ),
        });
        let chained_arr = build(&chained)["messages"].as_array().unwrap().clone();
        assert_eq!(chained_arr[2]["reasoning_content"], "Step-by-step analysis");

        let after_text_turn = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("Fix bug"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "Previous turn thought" },
                    { "type": "text", "text": "Done" }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!(
                    "[Message from session \"Peer\" | session=s2 | terminal=term-2]\nNew request"
                ),
            },
        ];
        let text_arr = build(&after_text_turn)["messages"]
            .as_array()
            .unwrap()
            .clone();
        assert!(text_arr[2].get("reasoning_content").is_none());
    }

    #[test]
    fn alibaba_coding_plan_emits_enable_thinking_and_reasoning_content() {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("Inspect repo"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "Plan tool call" },
                    { "type": "tool_use", "id": "call_1", "name": "read", "input": { "path": "Cargo.toml" } }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "call_1", "content": "ok" }
                ]),
            },
        ];
        let enabled = build_request_body(&TurnRequestParams {
            provider: ProviderId::AlibabaCodingPlan,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "qwen3.7-plus",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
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
        assert_eq!(enabled["enable_thinking"], json!(true));
        assert!(enabled.get("reasoning_effort").is_none());
        assert_eq!(
            enabled["messages"][2]["reasoning_content"],
            "Plan tool call"
        );

        let disabled = build_request_body(&TurnRequestParams {
            provider: ProviderId::AlibabaCodingPlan,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "qwen3.7-plus",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
            effort: EffortLevel::Off,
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
        assert_eq!(disabled["enable_thinking"], json!(false));
        assert!(disabled.get("reasoning_effort").is_none());
    }

    #[test]
    fn mistral_emits_thinking_content_array_prompt_cache_key_and_none_effort() {
        let msgs = vec![
            WireMessage {
                role: MessageRole::User,
                content: json!("Inspect repo"),
            },
            WireMessage {
                role: MessageRole::Assistant,
                content: json!([
                    { "type": "thinking", "thinking": "Checking files" },
                    { "type": "tool_use", "id": "call_1", "name": "read", "input": { "path": "Cargo.toml" } }
                ]),
            },
            WireMessage {
                role: MessageRole::User,
                content: json!([
                    { "type": "tool_result", "tool_use_id": "call_1", "content": "ok" }
                ]),
            },
        ];
        let high = build_request_body(&TurnRequestParams {
            provider: ProviderId::Mistral,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "mistral-large-latest",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
            effort: EffortLevel::High,
            effort_control: EffortControl::Explicit,
            session_id: "sess-mistral",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: true,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        assert_eq!(high["reasoning_effort"], "high");
        assert_eq!(high["prompt_cache_key"], "sess-mistral");
        assert!(high["messages"][2].get("reasoning_content").is_none());
        assert_eq!(
            high["messages"][2]["content"],
            json!([
                {
                    "type": "thinking",
                    "thinking": [{ "type": "text", "text": "Checking files" }]
                }
            ])
        );

        let off = build_request_body(&TurnRequestParams {
            provider: ProviderId::Mistral,
            protocol: ProviderProtocol::OpenAiCompletions,
            model: "mistral-small-latest",
            system: "sys",
            messages: &msgs,
            tools: &[],
            max_tokens: 1024,
            effort: EffortLevel::Off,
            effort_control: EffortControl::Explicit,
            session_id: "sess-mistral",
            include_anthropic_web_search: false,
            read_only: false,
            cache_identity: None,
            anthropic_cache_markers: false,
            prompt_cache_key: true,
            prompt_cache_options: false,
            prompt_cache_breakpoints: false,
        });
        assert_eq!(off["reasoning_effort"], "none");
    }
}
