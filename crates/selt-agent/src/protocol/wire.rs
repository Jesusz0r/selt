//! SSE stream accumulators and normalized responses for all 5 kernel protocols.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

pub use crate::protocol::request::{TurnRequestParams, build_request_body};
use crate::protocol::sse::SseFrame;
use crate::protocol::wire_compat::extract_reported_usd;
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

/// Disjoint token usage normalized across all 5 kernel protocols.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ResponseUsage {
    pub uncached_input_tokens: Option<u64>,
    pub output_tokens: u64,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub reported_usd: Option<f64>,
}

impl ResponseUsage {
    /// Total prompt input tokens (`uncached + cache_read + cache_write`).
    pub fn total_input_tokens(&self) -> Option<u64> {
        if self.uncached_input_tokens.is_none()
            && self.cache_read_tokens.is_none()
            && self.cache_write_tokens.is_none()
        {
            return None;
        }
        Some(
            self.uncached_input_tokens
                .unwrap_or(0)
                .saturating_add(self.cache_read_tokens.unwrap_or(0))
                .saturating_add(self.cache_write_tokens.unwrap_or(0)),
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelResponse {
    pub blocks: Vec<Value>,
    pub stop_reason: StopReason,
    pub usage: ResponseUsage,
}

pub(super) enum PartialBlock {
    Text {
        text: String,
        citations: Vec<Value>,
    },
    Thinking {
        text: String,
        signature: Option<String>,
        reasoning_id: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        raw_args: String,
        direct_input: Option<Value>,
        thought_signature: Option<String>,
        completions_index: Option<u64>,
    },
    ServerBlock {
        raw: Value,
        raw_input_json: String,
    },
}

/// Stateful SSE stream reducer converting wire events into a normalized `ModelResponse`.
pub struct StreamAccumulator {
    protocol: ProviderProtocol,
    pub(super) blocks: Vec<PartialBlock>,
    pub(super) tool_index_by_id: BTreeMap<String, usize>,
    pub(super) google_seen_calls: BTreeSet<String>,
    pub(super) google_last_thought: String,
    pub(super) stop_reason: StopReason,
    pub(super) usage: ResponseUsage,
    pub(super) saw_terminal: bool,
}

impl StreamAccumulator {
    pub fn new(protocol: ProviderProtocol) -> Self {
        Self {
            protocol,
            blocks: Vec::new(),
            tool_index_by_id: BTreeMap::new(),
            google_seen_calls: BTreeSet::new(),
            google_last_thought: String::new(),
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage::default(),
            saw_terminal: false,
        }
    }

    pub fn saw_terminal(&self) -> bool {
        self.saw_terminal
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
                    self.merge_anthropic_usage(u);
                }
            }
            "content_block_start" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let cb = payload.get("content_block").unwrap_or(&Value::Null);
                let cb_type = cb.get("type").and_then(Value::as_str).unwrap_or("text");
                while self.blocks.len() <= idx {
                    self.blocks.push(PartialBlock::Text {
                        text: String::new(),
                        citations: Vec::new(),
                    });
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
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string),
                        reasoning_id: None,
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
                            thought_signature: None,
                            completions_index: None,
                        }
                    }
                    "server_tool_use" | "web_search_tool_result" => PartialBlock::ServerBlock {
                        raw: cb.clone(),
                        raw_input_json: String::new(),
                    },
                    _ => PartialBlock::Text {
                        text: cb
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string(),
                        citations: cb
                            .get("citations")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default(),
                    },
                };
            }
            "content_block_delta" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = payload.get("delta").unwrap_or(&Value::Null);
                let d_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(block) = self.blocks.get_mut(idx) {
                    match (block, d_type) {
                        (PartialBlock::Text { text, .. }, "text_delta") => {
                            if let Some(t) = delta.get("text").and_then(Value::as_str) {
                                text.push_str(t);
                                on_delta(StreamDelta::Text(t.to_string()));
                            }
                        }
                        (PartialBlock::Text { citations, .. }, "citations_delta") => {
                            if let Some(c) = delta.get("citation") {
                                citations.push(c.clone());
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
                                signature.get_or_insert_with(String::new).push_str(sig);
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
                        (PartialBlock::ServerBlock { raw_input_json, .. }, "input_json_delta") => {
                            if let Some(part) = delta.get("partial_json").and_then(Value::as_str) {
                                raw_input_json.push_str(part);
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
                    self.saw_terminal = true;
                }
                if let Some(u) = payload.get("usage") {
                    self.merge_anthropic_usage(u);
                }
            }
            "message_stop" => {
                self.saw_terminal = true;
            }
            _ => {}
        }
        Ok(())
    }

    fn merge_anthropic_usage(&mut self, u: &Value) {
        if let Some(v) = u.get("input_tokens").and_then(Value::as_u64) {
            self.usage.uncached_input_tokens = Some(v);
        }
        if let Some(v) = u.get("cache_read_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_read_tokens = Some(v);
        }
        if let Some(v) = u.get("cache_creation_input_tokens").and_then(Value::as_u64) {
            self.usage.cache_write_tokens = Some(v);
        }
        if let Some(v) = u.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output_tokens = v;
        }
    }

    fn merge_responses_usage(&mut self, u: &Value) {
        let cache_read = u
            .pointer("/input_tokens_details/cached_tokens")
            .and_then(Value::as_u64);
        if let Some(cr) = cache_read {
            self.usage.cache_read_tokens = Some(cr);
        }
        if let Some(total_in) = u.get("input_tokens").and_then(Value::as_u64) {
            self.usage.uncached_input_tokens =
                Some(total_in.saturating_sub(cache_read.unwrap_or(0)));
        }
        if let Some(out) = u.get("output_tokens").and_then(Value::as_u64) {
            self.usage.output_tokens = out;
        }
        if let Some(rt) = u
            .pointer("/output_tokens_details/reasoning_tokens")
            .and_then(Value::as_u64)
        {
            self.usage.reasoning_tokens = Some(rt);
        }
        if let Some(usd) = extract_reported_usd(u) {
            self.usage.reported_usd = Some(usd);
        }
    }

    fn capture_responses_reasoning_item(&mut self, item: &Value) {
        let encrypted = item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let summary = item
            .get("summary")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        if encrypted.is_none() && summary.is_empty() {
            return;
        }
        if let Some(PartialBlock::Thinking {
            text,
            signature,
            reasoning_id,
        }) = self.blocks.last_mut()
            && signature.is_none()
        {
            if text.is_empty() && !summary.is_empty() {
                *text = summary;
            }
            if encrypted.is_some() {
                *signature = encrypted;
            }
            if id.is_some() {
                *reasoning_id = id;
            }
            return;
        }
        self.blocks.push(PartialBlock::Thinking {
            text: summary,
            signature: encrypted,
            reasoning_id: id,
        });
    }

    fn capture_responses_function_call(
        &mut self,
        item: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) {
        let call_id = item
            .get("call_id")
            .or_else(|| item.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if call_id.is_empty() {
            return;
        }
        if let Some(&idx) = self.tool_index_by_id.get(call_id) {
            if let PartialBlock::ToolUse { raw_args, .. } = &mut self.blocks[idx]
                && raw_args.is_empty()
                && let Some(args) = item.get("arguments").and_then(Value::as_str)
            {
                *raw_args = args.to_string();
            }
            return;
        }
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let raw_args = item
            .get("arguments")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let idx = self.blocks.len();
        self.tool_index_by_id.insert(call_id.to_string(), idx);
        self.blocks.push(PartialBlock::ToolUse {
            id: call_id.to_string(),
            name: name.clone(),
            raw_args,
            direct_input: None,
            thought_signature: None,
            completions_index: None,
        });
        on_delta(StreamDelta::ToolCallStart {
            id: call_id.to_string(),
            name,
        });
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
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(t) = payload.get("delta").and_then(Value::as_str) {
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                }
            }
            "response.reasoning_summary_part.done" => {
                if let Some(t) = payload
                    .pointer("/part/text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    && !matches!(
                        self.blocks.last(),
                        Some(PartialBlock::Thinking { text, .. }) if !text.is_empty()
                    )
                {
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                }
            }
            "response.output_item.added" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    self.capture_responses_function_call(item, on_delta);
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
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => self.capture_responses_function_call(item, on_delta),
                    Some("reasoning") => self.capture_responses_reasoning_item(item),
                    _ => {}
                }
            }
            "response.incomplete" => {
                self.saw_terminal = true;
                self.stop_reason = StopReason::MaxTokens;
                if let Some(u) = payload.pointer("/response/usage") {
                    self.merge_responses_usage(u);
                }
            }
            "response.completed" => {
                self.saw_terminal = true;
                if let Some(u) = payload.pointer("/response/usage") {
                    self.merge_responses_usage(u);
                }
                if let Some(outputs) = payload
                    .pointer("/response/output")
                    .and_then(Value::as_array)
                {
                    for item in outputs {
                        match item.get("type").and_then(Value::as_str) {
                            Some("function_call") => {
                                self.capture_responses_function_call(item, on_delta)
                            }
                            Some("reasoning")
                                if !self.blocks.iter().any(|b| {
                                    matches!(
                                        b,
                                        PartialBlock::Thinking {
                                            signature: Some(_),
                                            ..
                                        }
                                    )
                                }) =>
                            {
                                self.capture_responses_reasoning_item(item);
                            }
                            _ => {}
                        }
                    }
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

    pub(super) fn append_text(&mut self, chunk: &str) {
        if let Some(PartialBlock::Text { text, .. }) = self.blocks.last_mut() {
            text.push_str(chunk);
        } else {
            self.blocks.push(PartialBlock::Text {
                text: chunk.to_string(),
                citations: Vec::new(),
            });
        }
    }

    pub(super) fn append_thinking(&mut self, chunk: &str) {
        if let Some(PartialBlock::Thinking { text, .. }) = self.blocks.last_mut() {
            text.push_str(chunk);
        } else {
            self.blocks.push(PartialBlock::Thinking {
                text: chunk.to_string(),
                signature: None,
                reasoning_id: None,
            });
        }
    }

    /// Snapshot any partial blocks accumulated so far (for interrupted/errored stream salvage).
    pub fn salvage_blocks(&self) -> Vec<Value> {
        let mut out = Vec::new();
        for block in &self.blocks {
            match block {
                PartialBlock::Text { text, .. } if !text.is_empty() => {
                    out.push(json!({ "type": "text", "text": text }));
                }
                PartialBlock::Thinking {
                    text, signature, ..
                } if !text.is_empty() => {
                    let mut obj = json!({ "type": "thinking", "thinking": text });
                    if let Some(sig) = signature {
                        obj["signature"] = Value::String(sig.clone());
                    }
                    out.push(obj);
                }
                _ => {}
            }
        }
        out
    }

    /// Finalize accumulated SSE blocks, failing if the stream reached EOF without a terminal event.
    pub fn finish_checked(self, saw_done: bool) -> Result<ModelResponse, String> {
        let complete = match self.protocol {
            ProviderProtocol::OpenAiResponses | ProviderProtocol::OpenAiCodexResponses => {
                self.saw_terminal
            }
            ProviderProtocol::AnthropicMessages => self.saw_terminal || saw_done,
            ProviderProtocol::OpenAiCompletions => self.saw_terminal || saw_done,
            ProviderProtocol::GoogleGenerate => self.saw_terminal,
        };
        if !complete {
            return Err("incomplete stream: EOF before terminal event".to_string());
        }
        Ok(self.finish())
    }

    /// Finalize accumulated SSE blocks into normalized `tool_use` / `text` / `thinking` JSON blocks.
    pub fn finish(self) -> ModelResponse {
        let mut out = Vec::new();
        let mut completions_tools: Vec<(u64, Value)> = Vec::new();
        let mut saw_tool_use = false;
        for block in self.blocks {
            match block {
                PartialBlock::Text { text, citations } if !text.is_empty() => {
                    let mut obj = json!({ "type": "text", "text": text });
                    if !citations.is_empty() {
                        obj["citations"] = Value::Array(citations);
                    }
                    out.push(obj);
                }
                PartialBlock::Thinking {
                    text,
                    signature,
                    reasoning_id,
                } if !text.is_empty() || signature.is_some() => {
                    let mut obj = json!({ "type": "thinking", "thinking": text });
                    if let Some(sig) = signature {
                        obj["signature"] = Value::String(sig);
                    }
                    if let Some(rid) = reasoning_id {
                        obj["reasoning_id"] = Value::String(rid);
                    }
                    out.push(obj);
                }
                PartialBlock::ToolUse {
                    id,
                    name,
                    raw_args,
                    direct_input,
                    thought_signature,
                    completions_index,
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
                    let mut obj = json!({
                        "type": "tool_use",
                        "id": id,
                        "name": name,
                        "input": input,
                    });
                    if let Some(sig) = thought_signature {
                        obj["thought_signature"] = Value::String(sig);
                    }
                    if let Some(cidx) = completions_index {
                        completions_tools.push((cidx, obj));
                    } else {
                        out.push(obj);
                    }
                }
                PartialBlock::ServerBlock {
                    mut raw,
                    raw_input_json,
                } => {
                    if !raw_input_json.is_empty()
                        && let Ok(parsed) = serde_json::from_str::<Value>(&raw_input_json)
                    {
                        raw["input"] = parsed;
                    }
                    out.push(raw);
                }
                _ => {}
            }
        }
        if !completions_tools.is_empty() {
            completions_tools.sort_by_key(|(idx, _)| *idx);
            out.extend(completions_tools.into_iter().map(|(_, v)| v));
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

pub(super) fn parse_stop_reason(raw: &str) -> StopReason {
    match raw {
        "end_turn" | "stop" | "STOP" => StopReason::EndTurn,
        "tool_use" | "tool_calls" => StopReason::ToolUse,
        "max_tokens" | "length" | "MAX_TOKENS" => StopReason::MaxTokens,
        "pause_turn" => StopReason::PauseTurn,
        other => StopReason::Other(other.to_string()),
    }
}
