//! OpenAI Completions and Google GenerateContent SSE stream reducers.

use serde_json::{Value, json};

use crate::protocol::wire::{
    PartialBlock, StopReason, StreamAccumulator, StreamDelta, parse_stop_reason,
};

impl StreamAccumulator {
    pub(super) fn feed_completions(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        if let Some(err) = payload.pointer("/error/message").and_then(Value::as_str) {
            let code = payload
                .pointer("/error/type")
                .or_else(|| payload.pointer("/error/code"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            return Err(match code {
                Some(c) if !err.to_ascii_lowercase().contains(&c.to_ascii_lowercase()) => {
                    format!("{c}: {err}")
                }
                _ => err.to_string(),
            });
        }
        if let Some(u) = payload.get("usage")
            && u.is_object()
        {
            let cache_read = u
                .pointer("/prompt_tokens_details/cached_tokens")
                .or_else(|| u.get("cached_tokens"))
                .and_then(Value::as_u64);
            if let Some(cr) = cache_read {
                self.usage.cache_read_tokens = Some(cr);
            }
            let cache_write = u
                .pointer("/prompt_tokens_details/cache_write_tokens")
                .and_then(Value::as_u64);
            if let Some(cw) = cache_write {
                self.usage.cache_write_tokens = Some(cw);
            }
            if let Some(total_in) = u.get("prompt_tokens").and_then(Value::as_u64) {
                self.usage.uncached_input_tokens = Some(
                    total_in
                        .saturating_sub(cache_read.unwrap_or(0))
                        .saturating_sub(cache_write.unwrap_or(0)),
                );
            }
            if let Some(out) = u.get("completion_tokens").and_then(Value::as_u64) {
                self.usage.output_tokens = out;
            }
            if let Some(rt) = u
                .pointer("/completion_tokens_details/reasoning_tokens")
                .and_then(Value::as_u64)
            {
                self.usage.reasoning_tokens = Some(rt);
            }
            if let Some(usd) = extract_reported_usd(u) {
                self.usage.reported_usd = Some(usd);
            }
        }
        if let Some(choices) = payload.get("choices").and_then(Value::as_array)
            && let Some(c0) = choices.first()
        {
            if let Some(reason) = c0.get("finish_reason").and_then(Value::as_str) {
                self.stop_reason = parse_stop_reason(reason);
                self.saw_terminal = true;
            }
            if let Some(delta) = c0.get("delta") {
                if let Some(r) = delta
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        delta
                            .get("reasoning")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                    .or_else(|| {
                        delta
                            .get("reasoning_text")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                    })
                {
                    self.append_thinking(r);
                    on_delta(StreamDelta::Thinking(r.to_string()));
                }
                match delta.get("content") {
                    Some(Value::String(t)) if !t.is_empty() => {
                        self.append_text(t);
                        on_delta(StreamDelta::Text(t.clone()));
                    }
                    Some(Value::Array(parts)) => {
                        for part in parts {
                            let ty = part.get("type").and_then(Value::as_str).unwrap_or("");
                            match ty {
                                "thinking" => {
                                    if let Some(nested) =
                                        part.get("thinking").and_then(Value::as_array)
                                    {
                                        for item in nested {
                                            if let Some(t) = item
                                                .get("text")
                                                .and_then(Value::as_str)
                                                .filter(|s| !s.is_empty())
                                            {
                                                self.append_thinking(t);
                                                on_delta(StreamDelta::Thinking(t.to_string()));
                                            }
                                        }
                                    } else if let Some(t) = part
                                        .get("thinking")
                                        .or_else(|| part.get("text"))
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        self.append_thinking(t);
                                        on_delta(StreamDelta::Thinking(t.to_string()));
                                    }
                                }
                                "text" => {
                                    if let Some(t) = part
                                        .get("text")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.is_empty())
                                    {
                                        self.append_text(t);
                                        on_delta(StreamDelta::Text(t.to_string()));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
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
                        let thought_sig = tc
                            .pointer("/extra_content/google/thought_signature")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string);
                        let block_idx = if let Some(&idx) = self.tool_index_by_id.get(&key) {
                            if let PartialBlock::ToolUse {
                                id: existing_id,
                                name: existing_name,
                                thought_signature,
                                ..
                            } = &mut self.blocks[idx]
                            {
                                if !name.is_empty() && existing_name.is_empty() {
                                    *existing_name = name.clone();
                                    on_delta(StreamDelta::ToolCallStart {
                                        id: existing_id.clone(),
                                        name: name.clone(),
                                    });
                                }
                                if thought_sig.is_some() && thought_signature.is_none() {
                                    *thought_signature = thought_sig;
                                }
                            }
                            idx
                        } else {
                            if let Some(prev_idx) = self.blocks.len().checked_sub(1) {
                                self.emit_tool_call_ready_at(prev_idx, on_delta);
                            }
                            let idx = self.blocks.len();
                            self.tool_index_by_id.insert(key, idx);
                            self.blocks.push(PartialBlock::ToolUse {
                                id: id.clone(),
                                name: name.clone(),
                                raw_args: String::new(),
                                direct_input: None,
                                thought_signature: thought_sig,
                                completions_index: Some(tc_idx),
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
            if c0.get("finish_reason").and_then(Value::as_str) == Some("tool_calls") {
                for idx in 0..self.blocks.len() {
                    self.emit_tool_call_ready_at(idx, on_delta);
                }
            }
        }
        Ok(())
    }

    pub(super) fn feed_google(
        &mut self,
        payload: &Value,
        on_delta: &mut dyn FnMut(StreamDelta),
    ) -> Result<(), String> {
        if let Some(err) = payload.pointer("/error/message").and_then(Value::as_str) {
            let status_code = payload
                .pointer("/error/status")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            return Err(match status_code {
                Some(s) if !err.to_ascii_lowercase().contains(&s.to_ascii_lowercase()) => {
                    format!("{s}: {err}")
                }
                _ => err.to_string(),
            });
        }
        if let Some(u) = payload.get("usageMetadata") {
            if let Some(cr) = u.get("cachedContentTokenCount").and_then(Value::as_u64) {
                self.usage.cache_read_tokens = Some(cr);
            }
            if let Some(prompt) = u.get("promptTokenCount").and_then(Value::as_u64) {
                self.usage.uncached_input_tokens =
                    Some(prompt.saturating_sub(self.usage.cache_read_tokens.unwrap_or(0)));
            }
            let cand_out = u.get("candidatesTokenCount").and_then(Value::as_u64);
            if let Some(co) = cand_out {
                self.google_candidates_tokens = Some(co);
            }
            let thoughts_out = u.get("thoughtsTokenCount").and_then(Value::as_u64);
            if let Some(rt) = thoughts_out {
                self.usage.reasoning_tokens = Some(rt);
            }
            if cand_out.is_some() || thoughts_out.is_some() {
                let effective_cand = self.google_candidates_tokens.unwrap_or(0);
                let effective_thoughts = self.usage.reasoning_tokens.unwrap_or(0);
                self.usage.output_tokens = effective_cand.saturating_add(effective_thoughts);
            }
        }
        if let Some(parts) = payload
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        {
            for part in parts {
                let sig = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    if let Some(t) = part.get("text").and_then(Value::as_str)
                        && t != self.google_last_thought
                    {
                        let delta = t
                            .strip_prefix(self.google_last_thought.as_str())
                            .unwrap_or(t);
                        if !delta.is_empty() {
                            self.append_thinking(delta);
                            on_delta(StreamDelta::Thinking(delta.to_string()));
                        }
                        self.google_last_thought = t.to_string();
                    }
                    if let Some(s) = sig {
                        if let Some(PartialBlock::Thinking { signature, .. }) =
                            self.blocks.last_mut()
                        {
                            *signature = Some(s);
                        } else {
                            self.blocks.push(PartialBlock::Thinking {
                                text: String::new(),
                                signature: Some(s),
                                reasoning_id: None,
                            });
                        }
                    }
                } else if let Some(t) = part
                    .get("text")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    self.append_text(t);
                    on_delta(StreamDelta::Text(t.to_string()));
                } else if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let args_val = fc.get("args").cloned().unwrap_or(json!({}));
                    let wire_id = fc
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string);
                    let dedup_key =
                        format!("{}:{}:{}", wire_id.as_deref().unwrap_or(""), name, args_val);
                    if !self.google_seen_calls.insert(dedup_key) {
                        continue;
                    }
                    let id = wire_id.unwrap_or_else(|| format!("gcall_{}", self.blocks.len() + 1));
                    on_delta(StreamDelta::ToolCallStart {
                        id: id.clone(),
                        name: name.clone(),
                    });
                    self.blocks.push(PartialBlock::ToolUse {
                        id,
                        name,
                        raw_args: String::new(),
                        direct_input: Some(args_val),
                        thought_signature: sig,
                        completions_index: None,
                    });
                    let idx = self.blocks.len() - 1;
                    self.emit_tool_call_ready_at(idx, on_delta);
                    self.stop_reason = StopReason::ToolUse;
                }
            }
        }
        if let Some(reason) = payload
            .pointer("/candidates/0/finishReason")
            .and_then(Value::as_str)
        {
            self.saw_terminal = true;
            if !self
                .blocks
                .iter()
                .any(|b| matches!(b, PartialBlock::ToolUse { .. }))
            {
                self.stop_reason = parse_stop_reason(reason);
            }
        }
        Ok(())
    }
}

pub(super) fn extract_reported_usd(u: &Value) -> Option<f64> {
    if let Some(ticks) = u.get("cost_in_usd_ticks").and_then(Value::as_f64)
        && ticks.is_finite()
        && ticks >= 0.0
    {
        return Some(ticks / 1e10);
    }
    if let Some(cost) = u.get("cost").and_then(Value::as_f64)
        && cost.is_finite()
        && cost >= 0.0
    {
        return Some(cost);
    }
    None
}
