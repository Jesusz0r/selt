//! Per-protocol request payload serializers for Anthropic, OpenAI, Codex, and Google.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::cache::{build_cached_prefix, stamp_history_cache};
use crate::models::{EffortControl, EffortLevel};
use crate::projection::WireMessage;
use crate::providers::ProviderProtocol;
use crate::session::MessageRole;

#[derive(Debug, Clone)]
pub struct TurnRequestParams<'a> {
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
    let mut prefix = build_cached_prefix(params.system, params.tools);
    if params.include_anthropic_web_search {
        prefix.tools.push(json!({
            "type": "web_search_20260209",
            "name": "web_search",
            "max_uses": 5,
        }));
    }
    let stamped_msgs = stamp_history_cache(&raw_messages);

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(params.model));
    obj.insert("max_tokens".into(), json!(params.max_tokens));
    obj.insert("stream".into(), json!(true));
    obj.insert("system".into(), Value::Array(prefix.system));
    obj.insert("tools".into(), Value::Array(prefix.tools));
    obj.insert("messages".into(), Value::Array(stamped_msgs));
    if params.effort_control == EffortControl::Explicit && params.effort != EffortLevel::Off {
        obj.insert("thinking".into(), json!({ "type": "adaptive" }));
        obj.insert(
            "output_config".into(),
            json!({ "effort": params.effort.as_str() }),
        );
    }
    Value::Object(obj)
}

fn build_responses_body(params: &TurnRequestParams<'_>) -> Value {
    let mut input = vec![json!({
        "role": "developer",
        "content": params.system,
    })];

    for m in params.messages {
        let role = match m.role {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
        };
        match &m.content {
            Value::String(text) => input.push(json!({ "role": role, "content": text })),
            Value::Array(blocks) => {
                for block in blocks {
                    let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
                    match ty {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                input.push(json!({ "role": role, "content": t }));
                            }
                        }
                        "tool_use" => {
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
                            let id = block
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            input.push(json!({
                                "type": "function_call_output",
                                "call_id": id,
                                "output": tool_result_string(block),
                            }));
                        }
                        _ => {}
                    }
                }
            }
            other => input.push(json!({ "role": role, "content": other })),
        }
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
            })
        })
        .collect();

    let mut obj = serde_json::Map::new();
    obj.insert("model".into(), json!(params.model));
    obj.insert("stream".into(), json!(true));
    obj.insert("input".into(), Value::Array(input));
    if !tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools));
    }
    if params.protocol == ProviderProtocol::OpenAiCodexResponses {
        obj.insert("instructions".into(), json!("See developer prompt."));
        obj.insert("store".into(), json!(false));
    }
    if !params.session_id.is_empty() {
        obj.insert("prompt_cache_key".into(), json!(params.session_id));
    }
    if params.effort_control == EffortControl::Explicit && params.effort != EffortLevel::Off {
        obj.insert(
            "reasoning".into(),
            json!({ "effort": params.effort.as_str() }),
        );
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
                let mut tool_calls = Vec::new();
                let mut tool_results = Vec::new();
                for block in blocks {
                    match block.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(Value::as_str) {
                                text_parts.push(t.to_string());
                            }
                        }
                        "tool_use" => {
                            let id = block.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = block.get("name").and_then(Value::as_str).unwrap_or("");
                            let args = block
                                .get("input")
                                .map(|v| v.to_string())
                                .unwrap_or_else(|| "{}".to_string());
                            tool_calls.push(json!({
                                "id": id,
                                "type": "function",
                                "function": { "name": name, "arguments": args },
                            }));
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
                        }
                        _ => {}
                    }
                }
                if !tool_results.is_empty() {
                    messages.extend(tool_results);
                } else {
                    let mut msg = json!({
                        "role": role,
                        "content": if text_parts.is_empty() { Value::Null } else { json!(text_parts.join("\n")) },
                    });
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
    if !tools.is_empty() {
        obj.insert("tools".into(), Value::Array(tools));
    }
    if params.effort_control == EffortControl::Explicit && params.effort != EffortLevel::Off {
        obj.insert("reasoning_effort".into(), json!(params.effort.as_str()));
    }
    Value::Object(obj)
}

fn build_google_body(params: &TurnRequestParams<'_>) -> Value {
    let mut call_names: BTreeMap<String, String> = BTreeMap::new();
    let mut contents = Vec::new();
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
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                parts.push(json!({ "text": t }));
                            }
                        }
                        "tool_use" => {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                            call_names.insert(id.to_string(), name.to_string());
                            parts.push(json!({
                                "functionCall": {
                                    "name": name,
                                    "args": b.get("input").cloned().unwrap_or(json!({})),
                                }
                            }));
                        }
                        "tool_result" => {
                            let id = b.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                            let name = call_names
                                .get(id)
                                .cloned()
                                .unwrap_or_else(|| "tool".to_string());
                            parts.push(json!({
                                "functionResponse": {
                                    "name": name,
                                    "response": { "content": tool_result_string(b) },
                                }
                            }));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        if !parts.is_empty() {
            contents.push(json!({ "role": role, "parts": parts }));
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
    gen_cfg.insert("maxOutputTokens".into(), json!(params.max_tokens));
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
        });
        let arr = with_search["tools"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["name"], "read_file");
        assert_eq!(arr[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(arr[1]["type"], "web_search_20260209");
        assert_eq!(arr[1]["name"], "web_search");
        assert_eq!(arr[1]["max_uses"], 5);
        assert!(arr[1].get("cache_control").is_none());

        let without_search = build_request_body(&TurnRequestParams {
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
        });
        assert_eq!(without_search["tools"].as_array().unwrap().len(), 1);
    }
}
