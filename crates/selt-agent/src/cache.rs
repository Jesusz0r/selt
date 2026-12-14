//! Prompt cache marker management, miss attribution, and usage indicators.
//!
//! Preserves Anthropic's 4-breakpoint limit (1 system + up to 3 tool markers),
//! 20-block lookback with consecutive `tool_use`/`tool_result` run coalescing,
//! `{ "type": "ephemeral" }` (5-minute default, no `ttl`), and token-weighted
//! `recent10` share tracking.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

pub const CACHE_MISS_NOISE_FLOOR: u64 = 1_024;
pub const ANTHROPIC_HISTORY_LOOKBACK: usize = 20;
const RECENT_WINDOW_MAX: usize = 10;

/// Documented Anthropic default 5-minute ephemeral cache marker (no `ttl`).
pub fn anthropic_cache_mark() -> Value {
    json!({ "type": "ephemeral" })
}

#[derive(Debug, Clone, PartialEq)]
pub struct CachedPrefix {
    pub system: Vec<Value>,
    pub tools: Vec<Value>,
}

/// Stamp Anthropic `cache_control` on `system` (consuming 1 of 4 breakpoints)
/// and up to 3 tool schemas (preferring existing markers or the final tool).
pub fn build_cached_prefix(system: &str, tools: &[Value]) -> CachedPrefix {
    let mark = anthropic_cache_mark();
    let mut tool_markers = 0usize;
    let last_idx = tools.len().saturating_sub(1);
    let mut copied_tools = Vec::with_capacity(tools.len());

    for (idx, tool) in tools.iter().enumerate() {
        let mut obj = tool.as_object().cloned().unwrap_or_default();
        let has_existing = obj.contains_key("cache_control");
        if has_existing && tool_markers < 3 {
            tool_markers += 1;
        } else if has_existing {
            obj.remove("cache_control");
        } else if !tools.is_empty() && idx == last_idx && tool_markers < 3 {
            tool_markers += 1;
            obj.insert("cache_control".to_string(), mark.clone());
        }
        copied_tools.push(Value::Object(obj));
    }

    CachedPrefix {
        system: vec![json!({
            "type": "text",
            "text": system,
            "cache_control": mark,
        })],
        tools: copied_tools,
    }
}

/// Stamp `cache_control` onto the newest eligible history block within the 20-block lookback.
/// Coalesces consecutive `tool_use` or `tool_result` runs into one lookback step, skips
/// `thinking`/`tool_use`, and never double-stamps an already-marked block.
pub fn stamp_history_cache(messages: &[Value]) -> Vec<Value> {
    let mut next = messages.to_vec();
    let mark = anthropic_cache_mark();
    let mut lookback = ANTHROPIC_HISTORY_LOOKBACK;

    for msg_idx in (0..next.len()).rev() {
        let Some(msg_obj) = next[msg_idx].as_object() else {
            continue;
        };
        match msg_obj.get("content") {
            Some(Value::String(text)) => {
                if lookback == 0 {
                    return next;
                }
                lookback -= 1;
                if text.is_empty() {
                    continue;
                }
                let mut cloned = msg_obj.clone();
                cloned.insert(
                    "content".to_string(),
                    Value::Array(vec![json!({
                        "type": "text",
                        "text": text,
                        "cache_control": mark,
                    })]),
                );
                next[msg_idx] = Value::Object(cloned);
                return next;
            }
            Some(Value::Array(blocks)) => {
                for block_idx in (0..blocks.len()).rev() {
                    let Some(block_obj) = blocks[block_idx].as_object() else {
                        continue;
                    };
                    let b_type = block_obj.get("type").and_then(Value::as_str).unwrap_or("");
                    let prev_type = if block_idx > 0 {
                        blocks[block_idx - 1]
                            .as_object()
                            .and_then(|o| o.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                    } else {
                        ""
                    };
                    let continues_run =
                        (b_type == "tool_use" || b_type == "tool_result") && prev_type == b_type;
                    if !continues_run {
                        if lookback == 0 {
                            return next;
                        }
                        lookback -= 1;
                    }
                    if !matches!(b_type, "text" | "tool_result" | "image") {
                        continue;
                    }
                    if block_obj.contains_key("cache_control") {
                        return next;
                    }
                    let mut updated_blocks = blocks.clone();
                    let mut updated_block = block_obj.clone();
                    updated_block.insert("cache_control".to_string(), mark);
                    updated_blocks[block_idx] = Value::Object(updated_block);
                    let mut cloned_msg = msg_obj.clone();
                    cloned_msg.insert("content".to_string(), Value::Array(updated_blocks));
                    next[msg_idx] = Value::Object(cloned_msg);
                    return next;
                }
            }
            _ => {}
        }
    }
    next
}

fn strip_blocks(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .map(|block| {
            let Some(obj) = block.as_object() else {
                return block.clone();
            };
            if !obj.contains_key("cache_control") {
                return block.clone();
            }
            let mut stripped: Map<String, Value> = obj.clone();
            stripped.remove("cache_control");
            Value::Object(stripped)
        })
        .collect()
}

/// Remove `cache_control` markers from `system`, `tools`, and `messages` content blocks.
pub fn strip_anthropic_cache_markers(body: &Value) -> Value {
    let Some(obj) = body.as_object() else {
        return body.clone();
    };
    let mut next = obj.clone();
    next.remove("cache_control");
    if let Some(Value::Array(sys)) = obj.get("system") {
        next.insert("system".to_string(), Value::Array(strip_blocks(sys)));
    }
    if let Some(Value::Array(tools)) = obj.get("tools") {
        next.insert("tools".to_string(), Value::Array(strip_blocks(tools)));
    }
    if let Some(Value::Array(messages)) = obj.get("messages") {
        let updated: Vec<Value> = messages
            .iter()
            .map(|msg| {
                let Some(m) = msg.as_object() else {
                    return msg.clone();
                };
                if let Some(Value::Array(blocks)) = m.get("content") {
                    let mut cloned = m.clone();
                    cloned.insert("content".to_string(), Value::Array(strip_blocks(blocks)));
                    Value::Object(cloned)
                } else {
                    msg.clone()
                }
            })
            .collect();
        next.insert("messages".to_string(), Value::Array(updated));
    }
    Value::Object(next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MissCause {
    PostRevision,
    IdleExpired,
    Unexplained,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheMissAttribution {
    pub missed_tokens: u64,
    pub cause: MissCause,
}

/// Attribute cache waste (`min(prev_total, current_total) - cached_read`) when above noise floor.
pub fn attribute_cache_miss(
    prev_total_input: Option<u64>,
    current_total_input: u64,
    cached_read: u64,
    post_revision: bool,
    idle_expired: bool,
) -> Option<CacheMissAttribution> {
    let prev = prev_total_input?;
    let expected = prev.min(current_total_input);
    let missed = expected.saturating_sub(cached_read);
    if missed <= CACHE_MISS_NOISE_FLOOR {
        return None;
    }
    let cause = if post_revision {
        MissCause::PostRevision
    } else if idle_expired {
        MissCause::IdleExpired
    } else {
        MissCause::Unexplained
    };
    Some(CacheMissAttribution {
        missed_tokens: missed,
        cause,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheSample {
    pub input_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
}

/// Tracks `last`, token-weighted `recent10`, `session`, and separate `summary` token usage.
#[derive(Debug, Default, Clone)]
pub struct CacheUsageTracker {
    active_model: Option<String>,
    recent10: VecDeque<CacheSample>,
    last: Option<CacheSample>,
    session_known_input: u64,
    session_known_cached: u64,
    session_has_unknown: bool,
    pub main_input_total: u64,
    pub main_output_total: u64,
    pub summary_input_total: u64,
    pub summary_output_total: u64,
}

impl CacheUsageTracker {
    pub fn record_main(
        &mut self,
        model: &str,
        input_tokens: Option<u64>,
        output_tokens: u64,
        cache_read_tokens: Option<u64>,
    ) {
        if self.active_model.as_deref() != Some(model) {
            self.active_model = Some(model.to_string());
            self.recent10.clear();
        }
        let sample = CacheSample {
            input_tokens,
            cache_read_tokens,
        };
        if self.recent10.len() == RECENT_WINDOW_MAX {
            self.recent10.pop_front();
        }
        self.recent10.push_back(sample);
        self.last = Some(sample);

        match (input_tokens, cache_read_tokens) {
            (Some(inp), Some(cr)) => {
                self.session_known_input = self.session_known_input.saturating_add(inp);
                self.session_known_cached = self.session_known_cached.saturating_add(cr);
            }
            _ => {
                self.session_has_unknown = true;
            }
        }
        if let Some(inp) = input_tokens {
            self.main_input_total = self.main_input_total.saturating_add(inp);
        }
        self.main_output_total = self.main_output_total.saturating_add(output_tokens);
    }

    pub fn record_summary(&mut self, input_tokens: u64, output_tokens: u64) {
        self.summary_input_total = self.summary_input_total.saturating_add(input_tokens);
        self.summary_output_total = self.summary_output_total.saturating_add(output_tokens);
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn last_share(&self) -> Option<f64> {
        let s = self.last?;
        let (inp, cr) = (s.input_tokens?, s.cache_read_tokens?);
        (inp > 0).then(|| (cr as f64 / inp as f64).min(1.0))
    }

    /// Token-weighted cache-read share across up to 10 recent main requests.
    /// Returns `None` (`--`) if any sample in the window lacks counters or total input is 0.
    pub fn recent10_share(&self) -> Option<f64> {
        if self.recent10.is_empty() {
            return None;
        }
        let mut total_in = 0u64;
        let mut total_cached = 0u64;
        for sample in &self.recent10 {
            let inp = sample.input_tokens?;
            let cr = sample.cache_read_tokens?;
            total_in = total_in.saturating_add(inp);
            total_cached = total_cached.saturating_add(cr);
        }
        (total_in > 0).then(|| (total_cached as f64 / total_in as f64).min(1.0))
    }

    pub fn session_share(&self) -> Option<f64> {
        if self.session_has_unknown || self.session_known_input == 0 {
            return None;
        }
        Some((self.session_known_cached as f64 / self.session_known_input as f64).min(1.0))
    }
}
