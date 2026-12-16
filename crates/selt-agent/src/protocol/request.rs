//! Per-protocol request payload serializers for Anthropic, OpenAI, Codex, and Google.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::cache::{
    build_cached_prefix, count_anthropic_cache_markers, stamp_history_cache,
    stamp_responses_cache_breakpoints,
};
use crate::cache_policy::CacheIdentity;
use crate::models::{
    ClaudeThinkingApi, EffortControl, EffortLevel, anthropic_web_search_tool_type,
    claude_budget_tokens, claude_thinking_api, include_encrypted_reasoning, is_o_series_model,
    opus45_composes_effort,
};
use crate::projection::WireMessage;
use crate::providers::{ProviderId, ProviderProtocol};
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

fn build_anthropic_body(params: &TurnRequestParams<'_>) -> Value {
    let raw_messages: Vec<Value> = params
        .messages
        .iter()
        .map(|m| {
            json!({
                "role": match m.role { MessageRole::User => "user", MessageRole::Assistant => "assistant" },
                "content": m.content,
            })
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
    let messages = if params.anthropic_cache_markers
        && count_anthropic_cache_markers(&system_blocks, &tools_blocks, &raw_messages) < 4
    {
        stamp_history_cache(&raw_messages)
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
                    obj.insert(
                        "thinking".into(),
                        json!({ "type": "enabled", "budget_tokens": budget }),
                    );
                    if opus45_composes_effort(params.model) {
                        obj.insert("output_config".into(), json!({ "effort": wire_effort }));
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
    ) || params.protocol == ProviderProtocol::OpenAiCodexResponses;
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
                            if role == "assistant"
                                && let Some(encrypted) = block
                                    .get("signature")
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
                                reasoning.insert("encrypted_content".into(), json!(encrypted));
                                reasoning.insert("summary".into(), Value::Array(summary));
                                if let Some(id) = block
                                    .get("reasoning_id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.is_empty())
                                {
                                    reasoning.insert("id".into(), json!(id));
                                }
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

    if params.prompt_cache_breakpoints {
        stamp_responses_cache_breakpoints(&mut input, 4);
    }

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
    if include_encrypted_reasoning(params.provider, params.model) {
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
    if params.prompt_cache_options {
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

fn build_completions_body(params: &TurnRequestParams<'_>) -> Value {
    let mut messages = vec![json!({ "role": "system", "content": params.system })];
    for m in params.messages {
        let role = match m.role {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
        };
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
                    let mut msg = json!({
                        "role": role,
                        "content": if text_parts.is_empty() { Value::Null } else { json!(text_parts.join("\n")) },
                    });
                    if !reasoning_parts.is_empty() {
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
    if params.effort_control == EffortControl::Explicit && params.effort != EffortLevel::Off {
        if params.provider == ProviderId::Google {
            obj.insert(
                "extra_body".into(),
                json!({
                    "google": {
                        "thinking_config": {
                            "thinking_level": params.effort.as_str(),
                            "include_thoughts": true,
                        }
                    }
                }),
            );
        } else {
            obj.insert("reasoning_effort".into(), json!(params.effort.as_str()));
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
}
