//! SSE stream accumulators and normalized responses for all 5 kernel protocols.

use std::collections::BTreeMap;

use serde_json::{Value, json};

pub use crate::protocol::request::{TurnRequestParams, build_request_body};
use crate::protocol::sse::SseFrame;
use crate::providers::ProviderProtocol;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamDelta {
    Thinking(String),
    Text(String),
    ToolCallStart { id: String, name: String },
    ToolCallDelta { id: String, args_delta: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    PauseTurn,
    Other(String),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ResponseUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelResponse {
    pub blocks: Vec<Value>,
    pub stop_reason: StopReason,
    pub usage: ResponseUsage,
}

enum PartialBlock {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        raw_args: String,
        direct_input: Option<Value>,
    },
}

/// Stateful SSE stream reducer converting wire events into a normalized `ModelResponse`.
pub struct StreamAccumulator {
    protocol: ProviderProtocol,
    blocks: Vec<PartialBlock>,
    tool_index_by_id: BTreeMap<String, usize>,
    stop_reason: StopReason,
    usage: ResponseUsage,
}

impl StreamAccumulator {
    pub fn new(protocol: ProviderProtocol) -> Self {
        Self {
            protocol,
            blocks: Vec::new(),
            tool_index_by_id: BTreeMap::new(),
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage::default(),
        }
    }

    pub fn feed(
        &mut self,
        frame: &SseFrame,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        let payload: Value = serde_json::from_str(&frame.data)
            .map_err(|e| format!("invalid SSE JSON payload: {e}"))?;
        match self.protocol {
            ProviderProtocol::AnthropicMessages => self.feed_anthropic(&payload, on_delta),
            ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
                self.feed_responses(&payload, on_delta)
            }
            ProviderProtocol::OpenAiCompletions => self.feed_completions(&payload, on_delta),
            ProviderProtocol::GoogleGenerate => self.feed_google(&payload, on_delta),
        }
    }

    fn feed_anthropic(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "error" => {
                let msg = payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                return Err(msg.to_string());
            }
            "message_start" => {
                if let Some(u) = payload.pointer("/message/usage") {
                    self.usage.input_tokens = u.get("input_tokens").and_then(Value::as_u64);
                    self.usage.cache_read_tokens =
                        u.get("cache_read_input_tokens").and_then(Value::as_u64);
                    self.usage.cache_write_tokens =
                        u.get("cache_creation_input_tokens").and_then(Value::as_u64);
                }
            }
            "content_block_start" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let cb = payload.get("content_block").unwrap_or(&Value::Null);
                let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("text");
                while self.blocks.len() <= idx {
                    self.blocks.push(PartialBlock::Text(String::new()));
                }
                self.blocks[idx] = match cb_type {
                    "thinking" => PartialBlock::Thinking {
                        text: cb
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        signature: cb
                            .get("signature")
                            .and_then(Value::as_str)
                            .map(ToString::to_string),
                    },
                    "tool_use" => {
                        let id = cb
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let name = cb
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        on_delta(StreamDelta::ToolCallStart {
                            id: id.clone(),
                            name: name.clone(),
                        });
                        PartialBlock::ToolUse {
                            id,
                            name,
                            raw_args: String::new(),
                            direct_input: None,
                        }
                    }
                    _ => PartialBlock::Text(
                        cb.get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                    ),
                };
            }
            "content_block_delta" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = payload.get("delta").unwrap_or(&Value::Null);
                let d_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(block) = self.blocks.get_mut(idx) {
                    match (block, d_type) {
                        (PartialBlock::Text(buf), "text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                buf.push_str(t);
                                on_delta(StreamDelta::Text(t.to_string()));
                            }
                        }
                        (PartialBlock::Thinking { text, .. }, "thinking_delta") => {
                            if let Some(t) = delta.get("thinking").and_then(Value::as_str) {
                                text.push_str(t);
                                on_delta(StreamDelta::Thinking(t.to_string()));
                            }
                        }
                        (PartialBlock::Thinking { signature, .. }, "signature_delta") => {
                            if let Some(sig) = delta.get("signature").and_then(Value::as_str) {
                                *signature = Some(sig.to_string());
                            }
                        }
                        (PartialBlock::ToolUse { id, raw_args, .. }, "input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                raw_args.push_str(part);
                                on_delta(StreamDelta::ToolCallDelta {
                                    id: id.clone(),
                                    args_delta: part.to_string(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
            "message_delta" => {
                if let Some(sr) = payload
                    .pointer("/delta/stop_reason")
                    .and_then(Value::as_str)
                {
                    self.stop_reason = parse_stop_reason(sr);
                }
                if let Some(out) = payload
                    .pointer("/usage/output_tokens")
                    .and_then(Value::as_u64)
                {
                    self.usage.output_tokens = out;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn feed_responses(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "error" | "response.failed" => {
                let msg = payload
                    .pointer("/error/message")
                    .or_else(|| payload.pointer("/response/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Responses stream error");
                return Err(msg.to_string());
            }
            "response.output_text.delta" => {
                if let Some(t) = payload.get("delta").and_then(Value::as_str) {
                    self.append_text(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                }
            }
            "response.reasoning_summary_text.delta" => {
                if let Some(t) = payload.get("delta").and_then(Value::as_str) {
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                }
            }
            "response.output_item.added" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = item
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    if !call_id.is_empty() && !self.tool_index_by_id.contains_key(&call_id) {
                        let idx = self.blocks.len();
                        self.tool_index_by_id.insert(call_id.clone(), idx);
                        self.blocks.push(PartialBlock::ToolUse {
                            id: call_id.clone(),
                            name: name.clone(),
                            raw_args: String::new(),
                            direct_input: None,
                        });
                        on_delta(StreamDelta::ToolCallStart { id: call_id, name });
                    }
                }
            }
            "response.function_call_arguments.delta" => {
                let id = payload
                    .get("call_id")
                    .or_else(|| payload.get("item_id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let delta = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                let target_idx = self.tool_index_by_id.get(id).copied().or_else(|| {
                    self.blocks
                        .iter()
                        .rposition(|b| matches!(b, PartialBlock::ToolUse { .. }))
                });
                if let Some(idx) = target_idx
                    && let PartialBlock::ToolUse {
                        id: tool_id,
                        raw_args,
                        ..
                    } = &mut self.blocks[idx]
                {
                    raw_args.push_str(delta);
                    on_delta(StreamDelta::ToolCallDelta {
                        id: tool_id.clone(),
                        args_delta: delta.to_string(),
                    });
                }
            }
            "response.output_item.done" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if let Some(&idx) = self.tool_index_by_id.get(call_id)
                        && let PartialBlock::ToolUse { raw_args, .. } = &mut self.blocks[idx]
                        && raw_args.is_empty()
                        && let Some(args) = item.get("arguments").and_then(Value::as_str)
                    {
                        *raw_args = args.to_string();
                    }
                }
            }
            "response.completed" => {
                if let Some(u) = payload.pointer("/response/usage") {
                    self.usage.input_tokens = u.get("input_tokens").and_then(Value::as_u64);
                    self.usage.output_tokens =
                        u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    self.usage.cache_read_tokens = u
                        .pointer("/input_tokens_details/cached_tokens")
                        .and_then(Value::as_u64);
                }
                if self
                    .blocks
                    .iter()
                    .any(|b| matches!(b, PartialBlock::ToolUse { .. }))
                {
                    self.stop_reason = StopReason::ToolUse;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn feed_completions(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        if let Some(err) = payload.pointer("/error/message").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        if let Some(u) = payload.get("usage")
            && u.is_object()
        {
            self.usage.input_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
            self.usage.output_tokens = u
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage.cache_read_tokens = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .and_then(Value::as_u64);
        }
        if let Some(choices) = payload.get("choices").and_then(Value::as_array)
            && let Some(c0) = choices.first()
        {
            if let Some(reason) = c0.get("finish_reason").and_then(Value::as_str) {
                self.stop_reason = parse_stop_reason(reason);
            }
            if let Some(delta) = c0.get("delta") {
                if let Some(r) = delta.get("reasoning_content").and_then(Value::as_str) {
                    self.append_thinking(r);
                    on_delta(StreamDelta::Thinking(r.to_string()));
                }
                if let Some(t) = delta.get("content").and_then(Value::as_str) {
                    self.append_text(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(Value::as_array) {
                    for tc in tcs {
                        let tc_idx = tc.get("index").and_then(Value::as_u64).unwrap_or(0);
                        let key = format!("tc_{tc_idx}");
                        let id = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| key.clone());
                        let name = tc
                            .pointer("/function/name")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let args_part = tc
                            .pointer("/function/arguments")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let block_idx = if let Some(&idx) = self.tool_index_by_id.get(&key) {
                            if !name.is_empty()
                                && let PartialBlock::ToolUse {
                                    id: existing_id,
                                    name: existing_name,
                                    ..
                                } = &mut self.blocks[idx]
                                && existing_name.is_empty()
                            {
                                *existing_name = name.clone();
                                on_delta(StreamDelta::ToolCallStart {
                                    id: existing_id.clone(),
                                    name: name.clone(),
                                });
                            }
                            idx
                        } else {
                            let idx = self.blocks.len();
                            self.tool_index_by_id.insert(key, idx);
                            self.blocks.push(PartialBlock::ToolUse {
                                id: id.clone(),
                                name: name.clone(),
                                raw_args: String::new(),
                                direct_input: None,
                            });
                            if !name.is_empty() {
                                on_delta(StreamDelta::ToolCallStart {
                                    id: id.clone(),
                                    name,
                                });
                            }
                            idx
                        };
                        if !args_part.is_empty()
                            && let PartialBlock::ToolUse { id, raw_args, .. } =
                                &mut self.blocks[block_idx]
                        {
                            raw_args.push_str(args_part);
                            on_delta(StreamDelta::ToolCallDelta {
                                id: id.clone(),
                                args_delta: args_part.to_string(),
                            });
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn feed_google(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        if let Some(err) = payload.pointer("/error/message").and_then(Value::as_str) {
            return Err(err.to_string());
        }
        if let Some(u) = payload.get("usageMetadata") {
            self.usage.input_tokens = u.get("promptTokenCount").and_then(Value::as_u64);
            self.usage.output_tokens = u
                .get("candidatesTokenCount")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage.cache_read_tokens = u.get("cachedContentTokenCount").and_then(Value::as_u64);
        }
        if let Some(parts) = payload
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(Value::as_bool) == Some(true)
                    && let Some(t) = part.get("text").and_then(Value::as_str)
                {
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                } else if let Some(t) = part.get("text").and_then(Value::as_str) {
                    self.append_text(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                } else if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let id = format!("gcall_{}", self.blocks.len() + 1);
                    on_delta(StreamDelta::ToolCallStart {
                        id: id.clone(),
                        name: name.clone(),
                    });
                    self.blocks.push(PartialBlock::ToolUse {
                        id,
                        name,
                        raw_args: String::new(),
                        direct_input: fc.get("args").cloned(),
                    });
                    self.stop_reason = StopReason::ToolUse;
                }
            }
        }
        if let Some(reason) = payload
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
            && !self
                .blocks
                .iter()
                .any(|b| matches!(b, PartialBlock::ToolUse { .. }))
        {
            self.stop_reason = parse_stop_reason(reason);
        }
        Ok(())
    }

    fn append_text(&mut self, chunk: &str) {
        if let Some(PartialBlock::Text(buf)) = self.blocks.last_mut() {
            buf.push_str(chunk);
        } else {
            self.blocks.push(PartialBlock::Text(chunk.to_string()));
        }
    }

    fn append_thinking(&mut self, chunk: &str) {
        if let Some(PartialBlock::Thinking { text, .. }) = self.blocks.last_mut() {
            text.push_str(chunk);
        } else {
            self.blocks.push(PartialBlock::Thinking {
                text: chunk.to_string(),
                signature: None,
            });
        }
    }

    /// Finalize accumulated SSE blocks into normalized `tool_use` / `text` / `thinking` JSON blocks.
    pub fn finish(self) -> ModelResponse {
        let mut out = Vec::new();
        let mut saw_tool_use = false;
        for block in self.blocks {
            match block {
                PartialBlock::Text(t) if !t.is_empty() => {
                    out.push(json!({ "type": "text", "text": t }));
                }
                PartialBlock::Thinking { text, signature } if !text.is_empty() => {
                    let mut obj = json!({ "type": "thinking", "thinking": text });
                    if let Some(sig) = signature {
                        obj["signature"] = Value::String(sig);
                    }
                    out.push(obj);
                }
                PartialBlock::ToolUse {
                    id,
                    name,
                    raw_args,
                    direct_input,
                } => {
                    saw_tool_use = true;
                    let allow_repair = !matches!(self.stop_reason, StopReason::MaxTokens);
                    let input = if let Some(v) = direct_input {
                        v
                    } else if raw_args.trim().is_empty() {
                        if allow_repair {
                            json!({})
                        } else {
                            Value::String(raw_args)
                        }
                    } else {
                        match crate::tool_dispatch::decode_tool_call_arguments(
                            &Value::String(raw_args.clone()),
                            true,
                            allow_repair,
                        ) {
                            Ok(map) => Value::Object(map),
                            Err(_) => Value::String(raw_args),
                        }
                    };
                    out.push(json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": input,
                    }));
                }
                _ => {}
            }
        }
        let stop_reason = if saw_tool_use
            && !matches!(
                self.stop_reason,
                StopReason::PauseTurn | StopReason::MaxTokens
            ) {
            StopReason::ToolUse
        } else {
            self.stop_reason
        };
        ModelResponse {
            blocks: out,
            stop_reason,
            usage: self.usage,
        }
    }
}

fn parse_stop_reason(raw: &str) -> StopReason {
    match raw {
        "end_turn" | "stop" | "STOP" => StopReason::EndTurn,
        "tool_use" | "tool_calls" => StopReason::ToolUse,
        "max_tokens" | "length" | "MAX_TOKENS" => StopReason::MaxTokens,
        "pause_turn" => StopReason::PauseTurn,
        other => StopReason::Other(other.to_string()),
    }
}
