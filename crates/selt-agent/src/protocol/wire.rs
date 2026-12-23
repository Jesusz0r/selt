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
    ToolCallStart {
        id: String,
        name: String,
    },
    ToolCallDelta {
        id: String,
        args_delta: String,
    },
    /// Emitted once a `tool_use` block's JSON arguments are complete during SSE streaming
    /// so read-only tools can begin executing concurrently before the turn stream ends.
    ToolCallReady {
        id: String,
        name: String,
        input: Value,
    },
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
    pub(super) ready_tool_ids: BTreeSet<String>,
    pub(super) google_seen_calls: BTreeSet<String>,
    pub(super) google_last_thought: String,
    pub(super) google_candidates_tokens: Option<u64>,
    pub(super) responses_saw_summary_delta: bool,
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
            ready_tool_ids: BTreeSet::new(),
            google_seen_calls: BTreeSet::new(),
            google_last_thought: String::new(),
            google_candidates_tokens: None,
            responses_saw_summary_delta: false,
            stop_reason: StopReason::EndTurn,
            usage: ResponseUsage::default(),
            saw_terminal: false,
        }
    }

    pub(super) fn emit_tool_call_ready_at(
        &mut self,
        block_idx: usize,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) {
        let Some(PartialBlock::ToolUse {
            id,
            name,
            raw_args,
            direct_input,
            ..
        }) = self.blocks.get(block_idx)
        else {
            return;
        };
        if id.trim().is_empty() || name.trim().is_empty() || self.ready_tool_ids.contains(id) {
            return;
        }
        let parsed = if let Some(val) = direct_input {
            val.as_object().cloned().map(Value::Object)
        } else if raw_args.trim().is_empty() {
            Some(json!({}))
        } else {
            crate::tool_dispatch::decode_tool_call_arguments(
                &Value::String(raw_args.clone()),
                true,
                true,
            )
            .ok()
            .map(Value::Object)
        };
        if let Some(input) = parsed {
            let id_owned = id.clone();
            let name_owned = name.clone();
            self.ready_tool_ids.insert(id_owned.clone());
            on_delta(StreamDelta::ToolCallReady {
                id: id_owned,
                name: name_owned,
                input,
            });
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
                let err_type = payload
                    .pointer("/error/type")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let msg = payload
                    .pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Anthropic stream error");
                return Err(match err_type {
                    Some(ty) if !msg.to_ascii_lowercase().contains(&ty.to_ascii_lowercase()) => {
                        format!("{ty}: {msg}")
                    }
                    _ => msg.to_string(),
                });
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
                    "thinking" => {
                        let initial_thinking = cb
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !initial_thinking.is_empty() {
                            on_delta(StreamDelta::Thinking(initial_thinking.clone()));
                        }
                        PartialBlock::Thinking {
                            text: initial_thinking,
                            signature: cb
                                .get("signature")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                                .map(ToString::to_string),
                            reasoning_id: None,
                        }
                    }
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
                    "server_tool_use" | "web_search_tool_result" | "redacted_thinking" => {
                        PartialBlock::ServerBlock {
                            raw: cb.clone(),
                            raw_input_json: String::new(),
                        }
                    }
                    _ => {
                        let initial_text = cb
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        if !initial_text.is_empty() {
                            on_delta(StreamDelta::Text(initial_text.clone()));
                        }
                        PartialBlock::Text {
                            text: initial_text,
                            citations: cb
                                .get("citations")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default(),
                        }
                    }
                };
            }
            "content_block_delta" => {
                let idx = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let delta = payload.get("delta").unwrap_or(&Value::Null);
                let d_type = delta.get("type").and_then(Value::as_str).unwrap_or("");
                if let Some(block) = self.blocks.get_mut(idx) {
                    match (block, d_type) {
                        (PartialBlock::Text { text, .. }, "text_delta") => {
                            if let Some(t) = delta
                                .get("text")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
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
                            if let Some(t) = delta
                                .get("thinking")
                                .and_then(Value::as_str)
                                .filter(|s| !s.is_empty())
                            {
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
            "content_block_stop" => {
                if let Some(idx) = payload.get("index").and_then(Value::as_u64) {
                    self.emit_tool_call_ready_at(idx as usize, on_delta);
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
        let cache_write = u
            .pointer("/input_tokens_details/cache_write_tokens")
            .and_then(Value::as_u64);
        if let Some(cw) = cache_write {
            self.usage.cache_write_tokens = Some(cw);
        }
        if let Some(total_in) = u.get("input_tokens").and_then(Value::as_u64) {
            self.usage.uncached_input_tokens = Some(
                total_in
                    .saturating_sub(cache_read.unwrap_or(0))
                    .saturating_sub(cache_write.unwrap_or(0)),
            );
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

    fn capture_responses_reasoning_item(
        &mut self,
        item: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) {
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
                    .filter_map(|p| {
                        p.get("text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            })
            .unwrap_or_default();
        if encrypted.is_none() && summary.is_empty() {
            return;
        }
        let existing_idx = if let Some(ref target_id) = id {
            self.blocks.iter().position(|b| {
                matches!(
                    b,
                    PartialBlock::Thinking {
                        reasoning_id: Some(rid),
                        ..
                    } if rid == target_id
                )
            })
        } else {
            None
        }
        .or_else(|| {
            if matches!(
                self.blocks.last(),
                Some(PartialBlock::Thinking {
                    signature: None,
                    reasoning_id: None,
                    ..
                })
            ) {
                Some(self.blocks.len() - 1)
            } else {
                None
            }
        })
        .or_else(|| {
            if !summary.is_empty() {
                let summary_trim = summary.trim();
                self.blocks.iter().position(|b| {
                    matches!(
                        b,
                        PartialBlock::Thinking { text, .. }
                            if text == &summary || (!summary_trim.is_empty() && text.trim() == summary_trim)
                    )
                })
            } else {
                None
            }
        });
        if let Some(idx) = existing_idx
            && let PartialBlock::Thinking {
                text,
                signature,
                reasoning_id,
            } = &mut self.blocks[idx]
        {
            if text.is_empty() && !summary.is_empty() {
                *text = summary.clone();
                on_delta(StreamDelta::Thinking(summary));
            }
            if signature.is_none() && encrypted.is_some() {
                *signature = encrypted;
            }
            if reasoning_id.is_none() && id.is_some() {
                *reasoning_id = id;
            }
            return;
        }
        if !summary.is_empty() {
            on_delta(StreamDelta::Thinking(summary.clone()));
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
        authoritative: bool,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) {
        let item_id = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let call_id = item
            .get("call_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(item_id)
            .unwrap_or("");
        if call_id.is_empty() {
            return;
        }
        let existing_idx = self
            .tool_index_by_id
            .get(call_id)
            .copied()
            .or_else(|| item_id.and_then(|id| self.tool_index_by_id.get(id).copied()));
        if let Some(idx) = existing_idx {
            self.tool_index_by_id.insert(call_id.to_string(), idx);
            if let Some(iid) = item_id {
                self.tool_index_by_id.insert(iid.to_string(), idx);
            }
            if let PartialBlock::ToolUse {
                id, name, raw_args, ..
            } = &mut self.blocks[idx]
            {
                if let Some(actual_call_id) = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    *id = actual_call_id.to_string();
                }
                if name.is_empty()
                    && let Some(n) = item
                        .get("name")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    *name = n.to_string();
                }
                if let Some(args) = item.get("arguments").and_then(Value::as_str)
                    && !args.is_empty()
                    && (authoritative || raw_args.is_empty())
                {
                    *raw_args = args.to_string();
                }
            }
            if authoritative {
                self.emit_tool_call_ready_at(idx, on_delta);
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
        if let Some(iid) = item_id {
            self.tool_index_by_id.insert(iid.to_string(), idx);
        }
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
        if authoritative {
            self.emit_tool_call_ready_at(idx, on_delta);
        }
    }

    fn resolve_responses_tool_index(&self, id: &str) -> Option<usize> {
        if !id.is_empty() {
            return self.tool_index_by_id.get(id).copied();
        }
        let mut found: Option<usize> = None;
        for (idx, block) in self.blocks.iter().enumerate() {
            if matches!(block, PartialBlock::ToolUse { .. }) {
                if found.is_some() {
                    return None;
                }
                found = Some(idx);
            }
        }
        found
    }

    fn feed_responses(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        let kind = payload.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "error" | "response.failed" => {
                let code = payload
                    .pointer("/error/code")
                    .or_else(|| payload.pointer("/error/type"))
                    .or_else(|| payload.pointer("/response/error/code"))
                    .or_else(|| payload.pointer("/response/error/type"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty());
                let msg = payload
                    .pointer("/error/message")
                    .or_else(|| payload.pointer("/response/error/message"))
                    .and_then(Value::as_str)
                    .unwrap_or("Responses stream error");
                return Err(match code {
                    Some(c) if !msg.to_ascii_lowercase().contains(&c.to_ascii_lowercase()) => {
                        format!("{c}: {msg}")
                    }
                    _ => msg.to_string(),
                });
            }
            "response.output_text.delta" => {
                if let Some(t) = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.append_text(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                }
            }
            "response.reasoning_summary_part.added" => {
                self.responses_saw_summary_delta = false;
                if payload
                    .get("summary_index")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)
                    > 0
                    && matches!(
                        self.blocks.last(),
                        Some(PartialBlock::Thinking { text, .. })
                            if !text.is_empty() && !text.ends_with('\n')
                    )
                {
                    self.append_thinking("\n\n");
                    on_delta(StreamDelta::Thinking("\n\n".to_string()));
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(t) = payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.responses_saw_summary_delta = true;
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                }
            }
            "response.reasoning_summary_part.done" => {
                if !self.responses_saw_summary_delta
                    && let Some(t) = payload
                        .pointer("/part/text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                {
                    self.append_thinking(t);
                    on_delta(StreamDelta::Thinking(t.to_string()));
                }
                self.responses_saw_summary_delta = false;
            }
            "response.output_item.added" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        self.capture_responses_function_call(item, false, on_delta);
                    }
                    Some("reasoning") => {
                        self.responses_saw_summary_delta = false;
                    }
                    _ => {}
                }
            }
            "response.function_call_arguments.delta" => {
                let id = resolve_responses_arg_target_id(payload);
                let delta = payload.get("delta").and_then(Value::as_str).unwrap_or("");
                if let Some(idx) = self.resolve_responses_tool_index(id)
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
            "response.function_call_arguments.done" => {
                let id = resolve_responses_arg_target_id(payload);
                if let Some(args) = payload
                    .get("arguments")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    && let Some(idx) = self.resolve_responses_tool_index(id)
                {
                    if let PartialBlock::ToolUse { raw_args, .. } = &mut self.blocks[idx] {
                        *raw_args = args.to_string();
                    }
                    self.emit_tool_call_ready_at(idx, on_delta);
                }
            }
            "response.output_item.done" => {
                let item = payload.get("item").unwrap_or(&Value::Null);
                match item.get("type").and_then(Value::as_str) {
                    Some("function_call") => {
                        self.capture_responses_function_call(item, true, on_delta)
                    }
                    Some("reasoning") => self.capture_responses_reasoning_item(item, on_delta),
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
                                self.capture_responses_function_call(item, true, on_delta)
                            }
                            Some("reasoning") => {
                                self.capture_responses_reasoning_item(item, on_delta);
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
        if chunk.is_empty() {
            return;
        }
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
        if chunk.is_empty() {
            return;
        }
        if self.protocol == ProviderProtocol::OpenAiCompletions
            && let Some(PartialBlock::Thinking {
                text,
                signature: None,
                ..
            }) = self.blocks.iter_mut().rev().find(|b| {
                !matches!(
                    b,
                    PartialBlock::ToolUse {
                        completions_index: Some(_),
                        ..
                    }
                )
            })
        {
            text.push_str(chunk);
            return;
        }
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

fn resolve_responses_arg_target_id(payload: &Value) -> &str {
    payload
        .get("call_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            payload
                .get("item_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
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

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_all(protocol: ProviderProtocol, frames: &[&str]) -> StreamAccumulator {
        let mut acc = StreamAccumulator::new(protocol);
        for data in frames {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: (*data).to_string(),
                },
                &mut |_| {},
            )
            .unwrap();
        }
        acc
    }

    #[test]
    fn responses_parallel_tool_calls_index_item_id_and_accept_authoritative_done() {
        let resp = feed_all(
            ProviderProtocol::OpenAiResponses,
            &[
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":""}}"#,
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"grep","arguments":""}}"#,
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}"#,
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_2","delta":"{\"pattern\":"}"#,
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"a.rs\"}"}"#,
                r#"{"type":"response.function_call_arguments.delta","item_id":"fc_2","delta":"\"foo\"}"}"#,
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"authoritative_a.rs\"}"}}"#,
                r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"grep","arguments":"{\"pattern\":\"foo\"}"}}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":100,"output_tokens":20}}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(resp.blocks.len(), 2);
        assert_eq!(resp.blocks[0]["id"], "call_1");
        assert_eq!(resp.blocks[0]["input"]["path"], "authoritative_a.rs");
        assert_eq!(resp.blocks[1]["id"], "call_2");
        assert_eq!(resp.blocks[1]["input"]["pattern"], "foo");
    }

    #[test]
    fn anthropic_redacted_thinking_passes_through_sse_verbatim() {
        let resp = feed_all(
            ProviderProtocol::AnthropicMessages,
            &[
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"enc_opaque_blob"}}"#,
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}"#,
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"hi"}}"#,
                r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":5}}"#,
                r#"{"type":"message_stop"}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(resp.blocks.len(), 2);
        assert_eq!(resp.blocks[0]["type"], "redacted_thinking");
        assert_eq!(resp.blocks[0]["data"], "enc_opaque_blob");
        assert_eq!(resp.blocks[1]["text"], "hi");
    }

    #[test]
    fn openrouter_cache_write_and_google_thoughts_output_tokens_are_accounted() {
        let resp = feed_all(
            ProviderProtocol::OpenAiResponses,
            &[
                r#"{"type":"response.output_text.delta","delta":"ok"}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":1000,"output_tokens":25,"input_tokens_details":{"cached_tokens":400,"cache_write_tokens":350}}}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(resp.usage.uncached_input_tokens, Some(250));
        assert_eq!(resp.usage.cache_read_tokens, Some(400));
        assert_eq!(resp.usage.cache_write_tokens, Some(350));
        assert_eq!(resp.usage.total_input_tokens(), Some(1000));

        let comp = feed_all(
            ProviderProtocol::OpenAiCompletions,
            &[
                r#"{"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":300,"cache_write_tokens":500}}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(comp.usage.uncached_input_tokens, Some(200));
        assert_eq!(comp.usage.cache_read_tokens, Some(300));
        assert_eq!(comp.usage.cache_write_tokens, Some(500));
        assert_eq!(comp.usage.total_input_tokens(), Some(1000));

        let goog = feed_all(
            ProviderProtocol::GoogleGenerate,
            &[
                r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"candidatesTokenCount":30,"thoughtsTokenCount":50}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(goog.usage.output_tokens, 80);
        assert_eq!(goog.usage.reasoning_tokens, Some(50));
    }

    #[test]
    fn responses_function_call_arguments_handles_null_or_empty_call_id_and_restricts_fallback() {
        // Parallel tool calls: null or empty call_id must fall back to item_id, and missing both
        // must NOT corrupt either tool call.
        let parallel = feed_all(
            ProviderProtocol::OpenAiResponses,
            &[
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":""}}"#,
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_2","call_id":"call_2","name":"grep","arguments":""}}"#,
                r#"{"type":"response.function_call_arguments.delta","call_id":null,"item_id":"fc_1","delta":"{\"path\":\"a.rs\"}"}"#,
                r#"{"type":"response.function_call_arguments.delta","call_id":"","item_id":"fc_2","delta":"{\"pattern\":\"bar\"}"}"#,
                r#"{"type":"response.function_call_arguments.delta","call_id":null,"item_id":"","delta":"CORRUPT"}"#,
                r#"{"type":"response.function_call_arguments.done","call_id":null,"item_id":"fc_1","arguments":"{\"path\":\"final_a.rs\"}"}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":50,"output_tokens":10}}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(parallel.blocks.len(), 2);
        assert_eq!(parallel.blocks[0]["input"]["path"], "final_a.rs");
        assert_eq!(parallel.blocks[1]["input"]["pattern"], "bar");

        // Single tool call: empty id falls back unambiguously to the sole ToolUse block.
        let single = feed_all(
            ProviderProtocol::OpenAiResponses,
            &[
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_only","call_id":"call_only","name":"read_file","arguments":""}}"#,
                r#"{"type":"response.function_call_arguments.delta","call_id":null,"delta":"{\"path\":\"only.rs\"}"}"#,
                r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(single.blocks.len(), 1);
        assert_eq!(single.blocks[0]["input"]["path"], "only.rs");
    }

    #[test]
    fn google_split_usage_chunks_preserve_cached_input_and_candidates_output() {
        let goog = feed_all(
            ProviderProtocol::GoogleGenerate,
            &[
                r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}],"usageMetadata":{"promptTokenCount":1000,"cachedContentTokenCount":400,"candidatesTokenCount":30}}"#,
                r#"{"candidates":[{"content":{"parts":[{"text":"!"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":1000,"thoughtsTokenCount":50}}"#,
            ],
        )
        .finish_checked(false)
        .unwrap();
        assert_eq!(goog.usage.cache_read_tokens, Some(400));
        assert_eq!(goog.usage.uncached_input_tokens, Some(600));
        assert_eq!(goog.usage.total_input_tokens(), Some(1000));
        assert_eq!(goog.usage.reasoning_tokens, Some(50));
        assert_eq!(goog.usage.output_tokens, 80);
    }

    #[test]
    fn completions_empty_content_and_reasoning_deltas_do_not_fragment_thinking() {
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiCompletions);
        let mut deltas = Vec::new();
        for data in [
            r#"{"choices":[{"delta":{"reasoning_content":"Let's ","content":""}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"check ","content":""}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"files.","content":""}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"","tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":\"a.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"","content":"Done"},"finish_reason":"tool_calls"}]}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        }
        assert!(
            !deltas.iter().any(
                |d| matches!(d, StreamDelta::Text(s) | StreamDelta::Thinking(s) if s.is_empty())
            )
        );
        let resp = acc.finish_checked(false).unwrap();
        assert_eq!(resp.blocks.len(), 3);
        assert_eq!(resp.blocks[0]["type"], "thinking");
        assert_eq!(resp.blocks[0]["thinking"], "Let's check files.");
        assert_eq!(resp.blocks[1]["type"], "text");
        assert_eq!(resp.blocks[1]["text"], "Done");
        assert_eq!(resp.blocks[2]["type"], "tool_use");
        assert_eq!(resp.blocks[2]["id"], "call_1");
    }

    #[test]
    fn responses_multi_part_reasoning_summary_separates_parts_and_handles_done_only() {
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiResponses);
        let mut deltas = Vec::new();
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1"}}"#,
            r#"{"type":"response.reasoning_summary_part.added","summary_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","summary_index":0,"delta":"First part."}"#,
            r#"{"type":"response.reasoning_summary_part.done","summary_index":0,"part":{"type":"summary_text","text":"First part."}}"#,
            r#"{"type":"response.reasoning_summary_part.added","summary_index":1,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_part.done","summary_index":1,"part":{"type":"summary_text","text":"Second part."}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"enc_1","summary":[{"type":"summary_text","text":"First part."},{"type":"summary_text","text":"Second part."}]}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        }
        let streamed_thinking: String = deltas
            .iter()
            .filter_map(|d| match d {
                StreamDelta::Thinking(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed_thinking, "First part.\n\nSecond part.");
        let resp = acc.finish_checked(false).unwrap();
        assert_eq!(resp.blocks.len(), 1);
        assert_eq!(resp.blocks[0]["type"], "thinking");
        assert_eq!(resp.blocks[0]["thinking"], "First part.\n\nSecond part.");
        assert_eq!(resp.blocks[0]["signature"], "enc_1");
        assert_eq!(resp.blocks[0]["reasoning_id"], "rs_1");
    }

    #[test]
    fn google_empty_text_part_does_not_split_thinking() {
        let mut acc = StreamAccumulator::new(ProviderProtocol::GoogleGenerate);
        let mut deltas = Vec::new();
        for data in [
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":"part1"}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"text":""}]}}]}"#,
            r#"{"candidates":[{"content":{"parts":[{"thought":true,"text":" part2"}]},"finishReason":"STOP"}]}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        }
        assert!(
            !deltas
                .iter()
                .any(|d| matches!(d, StreamDelta::Text(s) if s.is_empty()))
        );
        let resp = acc.finish_checked(false).unwrap();
        assert_eq!(resp.blocks.len(), 1);
        assert_eq!(resp.blocks[0]["type"], "thinking");
        assert_eq!(resp.blocks[0]["thinking"], "part1 part2");
    }

    #[test]
    fn responses_without_encrypted_content_does_not_duplicate_thinking_on_completed() {
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiResponses);
        let mut deltas = Vec::new();
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_no_enc"}}"#,
            r#"{"type":"response.reasoning_summary_part.added","summary_index":0,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","summary_index":0,"delta":"Part 1."}"#,
            r#"{"type":"response.reasoning_summary_part.done","summary_index":0,"part":{"type":"summary_text","text":"Part 1."}}"#,
            r#"{"type":"response.reasoning_summary_part.added","summary_index":1,"part":{"type":"summary_text","text":""}}"#,
            r#"{"type":"response.reasoning_summary_text.delta","summary_index":1,"delta":"Part 2."}"#,
            r#"{"type":"response.reasoning_summary_part.done","summary_index":1,"part":{"type":"summary_text","text":"Part 2."}}"#,
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_no_enc","summary":[{"type":"summary_text","text":"Part 1."},{"type":"summary_text","text":"Part 2."}]}}"#,
            r#"{"type":"response.output_text.delta","delta":"Final answer."}"#,
            r#"{"type":"response.completed","response":{"output":[{"type":"reasoning","id":"rs_no_enc","summary":[{"type":"summary_text","text":"Part 1."},{"type":"summary_text","text":"Part 2."}]},{"type":"message","content":[{"type":"output_text","text":"Final answer."}]}],"usage":{"input_tokens":10,"output_tokens":5}}}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| deltas.push(d),
            )
            .unwrap();
        }
        let streamed_thinking: String = deltas
            .iter()
            .filter_map(|d| match d {
                StreamDelta::Thinking(s) => Some(s.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(streamed_thinking, "Part 1.\n\nPart 2.");
        let resp = acc.finish_checked(false).unwrap();
        assert_eq!(resp.blocks.len(), 2);
        assert_eq!(resp.blocks[0]["type"], "thinking");
        assert_eq!(resp.blocks[0]["thinking"], "Part 1.\n\nPart 2.");
        assert_eq!(resp.blocks[0]["reasoning_id"], "rs_no_enc");
        assert_eq!(resp.blocks[1]["type"], "text");
        assert_eq!(resp.blocks[1]["text"], "Final answer.");
    }

    #[test]
    fn tool_call_ready_emits_once_per_completed_tool_across_protocols() {
        // Anthropic: emits on content_block_stop.
        let mut acc = StreamAccumulator::new(ProviderProtocol::AnthropicMessages);
        let mut ready = Vec::new();
        for data in [
            r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"read_file","input":{}}}"#,
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"a.rs\"}"}}"#,
            r#"{"type":"content_block_stop","index":0}"#,
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":5}}"#,
            r#"{"type":"message_stop"}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| {
                    if let StreamDelta::ToolCallReady { id, name, input } = d {
                        ready.push((id, name, input));
                    }
                },
            )
            .unwrap();
        }
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, "tu_1");
        assert_eq!(ready[0].1, "read_file");
        assert_eq!(ready[0].2["path"], "a.rs");

        // OpenAI Responses: emits once even when both arguments.done and output_item.done fire.
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiResponses);
        ready.clear();
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"grep","arguments":""}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"pattern\":\"foo\"}"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"grep","arguments":"{\"pattern\":\"foo\"}"}}"#,
            r#"{"type":"response.completed","response":{"usage":{"input_tokens":10,"output_tokens":5}}}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| {
                    if let StreamDelta::ToolCallReady { id, name, input } = d {
                        ready.push((id, name, input));
                    }
                },
            )
            .unwrap();
        }
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].0, "call_1");
        assert_eq!(ready[0].2["pattern"], "foo");

        // OpenAI Completions: emits previous tool when next starts, and final tool on finish_reason.
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiCompletions);
        ready.clear();
        for data in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c_1","function":{"name":"read_file","arguments":"{\"path\":\"x.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"c_2","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| {
                    if let StreamDelta::ToolCallReady { id, name, input } = d {
                        ready.push((id, name, input));
                    }
                },
            )
            .unwrap();
        }
        assert_eq!(ready.len(), 2);
        assert_eq!(ready[0].0, "c_1");
        assert_eq!(ready[1].0, "c_2");
        assert_eq!(ready[1].2["pattern"], "*.rs");

        // Interleaved OpenAI Completions chunks: partial tool 0 when tool 1 starts must not
        // poison ready_tool_ids, and finish_reason flushes both completed tools.
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiCompletions);
        ready.clear();
        for data in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"i_1","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"i_2","function":{"name":"glob","arguments":"{\"pattern\":\"*.rs\"}"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.rs\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| {
                    if let StreamDelta::ToolCallReady { id, name, input } = d {
                        ready.push((id, name, input));
                    }
                },
            )
            .unwrap();
        }
        assert_eq!(ready.len(), 2);
        assert_eq!(ready[0].0, "i_1");
        assert_eq!(ready[0].2["path"], "a.rs");
        assert_eq!(ready[1].0, "i_2");
        assert_eq!(ready[1].2["pattern"], "*.rs");
    }

    #[test]
    fn completions_parses_mistral_array_delta_thinking_and_cached_tokens() {
        let mut acc = StreamAccumulator::new(ProviderProtocol::OpenAiCompletions);
        let mut thinking = String::new();
        let mut text = String::new();
        for data in [
            r#"{"choices":[{"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"Step 1. "}]}]}}]}"#,
            r#"{"choices":[{"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"Step 2."}]}]}}]}"#,
            r#"{"choices":[{"delta":{"content":[{"type":"text","text":"Done."}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":100,"cached_tokens":64,"completion_tokens":12}}"#,
        ] {
            acc.feed(
                &SseFrame {
                    event: None,
                    data: data.to_string(),
                },
                &mut |d| match d {
                    StreamDelta::Thinking(t) => thinking.push_str(&t),
                    StreamDelta::Text(t) => text.push_str(&t),
                    _ => {}
                },
            )
            .unwrap();
        }
        let resp = acc.finish();
        assert_eq!(thinking, "Step 1. Step 2.");
        assert_eq!(text, "Done.");
        assert_eq!(resp.usage.cache_read_tokens, Some(64));
        assert_eq!(resp.usage.uncached_input_tokens, Some(36));
        assert_eq!(resp.usage.output_tokens, 12);
        assert_eq!(resp.blocks.len(), 2);
        assert_eq!(resp.blocks[0]["type"], "thinking");
        assert_eq!(resp.blocks[0]["thinking"], "Step 1. Step 2.");
        assert_eq!(resp.blocks[1]["type"], "text");
        assert_eq!(resp.blocks[1]["text"], "Done.");
    }
}
