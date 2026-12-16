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

/// Count Anthropic `cache_control` breakpoints across `system`, `tools`, and `messages`.
pub fn count_anthropic_cache_markers(
    system: &[Value],
    tools: &[Value],
    messages: &[Value],
) -> usize {
    let mut count = 0usize;
    for b in system {
        if b.get("cache_control").is_some() {
            count += 1;
        }
    }
    for t in tools {
        if t.get("cache_control").is_some() {
            count += 1;
        }
    }
    for m in messages {
        if let Some(blocks) = m.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("cache_control").is_some() {
                    count += 1;
                }
            }
        }
    }
    count
}

/// Stamp explicit `prompt_cache_breakpoint: { mode: "explicit" }` onto the first developer/prefix
/// `input_text` and up to `max_breakpoints - 1` newest `input_text` items in a Responses `input`
/// array (`v0.1.80:openai-compat/responses.ts:markPrefixThenTail`).
pub fn stamp_responses_cache_breakpoints(input: &mut [Value], max_breakpoints: usize) -> usize {
    if max_breakpoints == 0 || input.is_empty() {
        return 0;
    }
    let mut locations: Vec<(usize, usize)> = Vec::new();
    for (msg_idx, item) in input.iter().enumerate() {
        let Some(parts) = item.get("content").and_then(Value::as_array) else {
            continue;
        };
        for (part_idx, part) in parts.iter().enumerate() {
            if part.get("type").and_then(Value::as_str) == Some("input_text")
                && part
                    .get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty())
            {
                locations.push((msg_idx, part_idx));
            }
        }
    }
    if locations.is_empty() {
        return 0;
    }
    let mut chosen: Vec<(usize, usize)> = Vec::new();
    chosen.push(locations[0]);
    if max_breakpoints > 1 && locations.len() > 1 {
        let tail_count = (max_breakpoints - 1).min(locations.len() - 1);
        let start = locations.len() - tail_count;
        for &loc in &locations[start..] {
            if !chosen.contains(&loc) {
                chosen.push(loc);
            }
        }
    }
    let bp = json!({ "mode": "explicit" });
    let mut stamped = 0usize;
    for (msg_idx, part_idx) in chosen {
        if let Some(parts) = input[msg_idx]
            .get_mut("content")
            .and_then(Value::as_array_mut)
            && let Some(part_obj) = parts.get_mut(part_idx).and_then(Value::as_object_mut)
        {
            part_obj.insert("prompt_cache_breakpoint".to_string(), bp.clone());
            stamped += 1;
        }
    }
    stamped
}

/// Remove rejected OpenAI/OpenRouter Responses cache fields for HTTP 400 fallback.
pub fn strip_responses_cache_fields(
    body: &Value,
    strip_options: bool,
    strip_breakpoints: bool,
    strip_key: bool,
) -> Value {
    let Some(obj) = body.as_object() else {
        return body.clone();
    };
    let mut next = obj.clone();
    if strip_options {
        next.remove("prompt_cache_options");
    }
    if strip_key {
        next.remove("prompt_cache_key");
    }
    if strip_breakpoints && let Some(Value::Array(items)) = obj.get("input") {
        let updated: Vec<Value> = items
            .iter()
            .map(|item| {
                let Some(m) = item.as_object() else {
                    return item.clone();
                };
                if let Some(Value::Array(parts)) = m.get("content") {
                    let stripped_parts: Vec<Value> = parts
                        .iter()
                        .map(|p| {
                            let Some(po) = p.as_object() else {
                                return p.clone();
                            };
                            if !po.contains_key("prompt_cache_breakpoint") {
                                return p.clone();
                            }
                            let mut c = po.clone();
                            c.remove("prompt_cache_breakpoint");
                            Value::Object(c)
                        })
                        .collect();
                    let mut cloned = m.clone();
                    cloned.insert("content".to_string(), Value::Array(stripped_parts));
                    Value::Object(cloned)
                } else {
                    item.clone()
                }
            })
            .collect();
        next.insert("input".to_string(), Value::Array(updated));
    }
    Value::Object(next)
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
    CachePolicyFallback,
    CacheKeyChanged,
    ModelSettingsChanged,
    ToolSchemaChanged,
    StablePrefixChanged,
    MessagePrefixChanged,
    WorkingSetChanged,
    PostRevision,
    IdleExpired,
    PossibleIdleExpiry,
    CachePolicyChanged,
    BackendOrUnknown,
    Unknown,
    Unexplained,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheMissContext {
    pub policy_fallback: bool,
    pub cache_key_changed: bool,
    pub model_settings_changed: bool,
    pub tool_schema_changed: bool,
    pub stable_prefix_changed: bool,
    pub message_prefix_changed: bool,
    pub working_set_changed: bool,
    pub post_revision: bool,
    pub idle_expired: bool,
    pub possible_idle_expiry: bool,
    pub cache_policy_changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheMissAttribution {
    pub missed_tokens: u64,
    pub cause: MissCause,
}

/// Full 13-cause cache miss classifier (`v0.1.80:cache.ts:classifyCacheMiss`).
pub fn classify_cache_miss(
    prev_total_input: Option<u64>,
    current_total_input: u64,
    cached_read: u64,
    ctx: CacheMissContext,
) -> Option<CacheMissAttribution> {
    let prev = prev_total_input?;
    let expected = prev.min(current_total_input);
    let missed = expected.saturating_sub(cached_read);
    if missed <= CACHE_MISS_NOISE_FLOOR {
        return None;
    }
    let cause = if ctx.policy_fallback {
        MissCause::CachePolicyFallback
    } else if ctx.cache_key_changed {
        MissCause::CacheKeyChanged
    } else if ctx.model_settings_changed {
        MissCause::ModelSettingsChanged
    } else if ctx.tool_schema_changed {
        MissCause::ToolSchemaChanged
    } else if ctx.stable_prefix_changed {
        MissCause::StablePrefixChanged
    } else if ctx.message_prefix_changed {
        MissCause::MessagePrefixChanged
    } else if ctx.working_set_changed {
        MissCause::WorkingSetChanged
    } else if ctx.post_revision {
        MissCause::PostRevision
    } else if ctx.idle_expired {
        MissCause::IdleExpired
    } else if ctx.possible_idle_expiry {
        MissCause::PossibleIdleExpiry
    } else if ctx.cache_policy_changed {
        MissCause::CachePolicyChanged
    } else {
        MissCause::Unexplained
    };
    Some(CacheMissAttribution {
        missed_tokens: missed,
        cause,
    })
}

/// Attribute cache waste (`min(prev_total, current_total) - cached_read`) when above noise floor.
pub fn attribute_cache_miss(
    prev_total_input: Option<u64>,
    current_total_input: u64,
    cached_read: u64,
    post_revision: bool,
    idle_expired: bool,
) -> Option<CacheMissAttribution> {
    classify_cache_miss(
        prev_total_input,
        current_total_input,
        cached_read,
        CacheMissContext {
            post_revision,
            idle_expired,
            ..CacheMissContext::default()
        },
    )
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheFlipTally {
    pub expected_hits: u64,
    pub unexpected_flips: u64,
}

impl CacheFlipTally {
    pub fn record(&mut self, miss: Option<&CacheMissAttribution>) {
        match miss {
            None => self.expected_hits = self.expected_hits.saturating_add(1),
            Some(m)
                if matches!(
                    m.cause,
                    MissCause::PostRevision
                        | MissCause::IdleExpired
                        | MissCause::PossibleIdleExpiry
                ) => {}
            Some(_) => self.unexpected_flips = self.unexpected_flips.saturating_add(1),
        }
    }
}

/// Total input tokens across disjoint `(uncached_input, cache_read, cache_write)` counters
/// (`v0.1.80:cache.ts:cacheInputTokens`).
pub fn cache_input_tokens(
    uncached_input: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
) -> Option<u64> {
    let base = uncached_input?;
    Some(
        base.saturating_add(cache_read.unwrap_or(0))
            .saturating_add(cache_write.unwrap_or(0)),
    )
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

    /// Formats the live status-bar usage/cache summary line matching
    /// `v0.1.80:agent-core/main/usage-indicators.ts::UsageIndicators.format`.
    pub fn format_status_usage(
        &self,
        context_tokens: u64,
        max_context: u64,
        last_usd: Option<f64>,
        flips: &CacheFlipTally,
    ) -> String {
        fn compact_tokens(n: u64) -> String {
            if n >= 1_000_000 {
                format!("{:.1}M", n as f64 / 1_000_000.0)
            } else if n >= 1_000 {
                format!("{:.1}k", n as f64 / 1_000.0)
            } else {
                n.to_string()
            }
        }
        fn share_pct(v: Option<f64>) -> String {
            match v {
                Some(s) if s.is_finite() => format!("{}%", (s * 100.0).round() as u64),
                _ => "--".to_string(),
            }
        }

        let total_in = self
            .main_input_total
            .saturating_add(self.summary_input_total);
        let total_out = self
            .main_output_total
            .saturating_add(self.summary_output_total);
        let mut cache_label = format!(
            "cache last {} · recent10 {} · session {}",
            share_pct(self.last_share()),
            share_pct(self.recent10_share()),
            share_pct(self.session_share()),
        );
        if self.summary_input_total > 0 || self.summary_output_total > 0 {
            cache_label.push_str(&format!(
                " · summary {} in/{} out",
                compact_tokens(self.summary_input_total),
                compact_tokens(self.summary_output_total),
            ));
        }

        let limit = max_context.max(1);
        let ctx_pct = ((context_tokens as f64 / limit as f64) * 100.0).round() as u64;
        let mut line = format!(
            "tokens {} in/{} out · {} · context ~{}/{} {}%",
            compact_tokens(total_in),
            compact_tokens(total_out),
            cache_label,
            compact_tokens(context_tokens),
            compact_tokens(limit),
            ctx_pct,
        );
        if let Some(usd) = last_usd.filter(|u| u.is_finite() && *u >= 0.0) {
            line.push_str(&format!(" · last ${usd:.4}"));
        }
        let flip_evals = flips.expected_hits.saturating_add(flips.unexpected_flips);
        if flip_evals > 0 {
            line.push_str(&format!(" · flips {}/{flip_evals}", flips.unexpected_flips));
        }
        line
    }
}
