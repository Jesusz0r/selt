//! Context hysteresis, cost-driven compaction, deterministic file inventories,
//! emergency overflow stubbing, and last-resort truncation planning.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::hash::stable_json;
use crate::session::{MessageRole, ReplayContent, ReplayMessage};

pub const HIGH_WATER: f64 = 0.8;
pub const LOW_WATER: f64 = 0.6;
pub const PROTECT_TURNS: usize = 2;
pub const CACHE_MISS_COMPACT_TOKENS: u64 = 100_000;
pub const COMPACT_COST_REFERENCE_WINDOW: u64 = 2 * CACHE_MISS_COMPACT_TOKENS;
const CACHE_MISS_COMPACT_SHARE: f64 = 0.5;
pub const IMAGE_TOKEN_ESTIMATE: u64 = 2_000;
const SUMMARY_SERIALIZE_MAX_CHARS: usize = 120_000;

/// Conservative water-mark token estimate (`ceil(bytes / 3)`).
pub fn estimate_tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(3)
}

pub fn estimate_message_tokens(msg: &ReplayMessage) -> u64 {
    if let Some(t) = msg.tokens {
        return t;
    }
    match &msg.content {
        ReplayContent::Text(s) => estimate_tokens(s),
        ReplayContent::Blocks(blocks) => {
            let mut total = 0u64;
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("image") {
                    total = total.saturating_add(IMAGE_TOKEN_ESTIMATE);
                } else {
                    total = total.saturating_add((stable_json(block).len() as u64).div_ceil(3));
                }
            }
            total
        }
    }
}

/// True only for genuine user prompt turns, never tool-result messages (avoids splitting tool pairs).
pub fn is_user_prompt(msg: &ReplayMessage) -> bool {
    if msg.role != MessageRole::User {
        return false;
    }
    match &msg.content {
        ReplayContent::Text(_) => true,
        ReplayContent::Blocks(blocks) => {
            let mut saw_prompt_block = false;
            for block in blocks {
                let Some(ty) = block.get("type").and_then(Value::as_str) else {
                    continue;
                };
                if ty == "tool_result" || ty == "web_search_tool_result" {
                    return false;
                }
                if ty == "text" || ty == "image" {
                    saw_prompt_block = true;
                }
            }
            saw_prompt_block
        }
    }
}

/// Return index of the first protected message covering the newest `protect_turns` user prompts.
pub fn protected_boundary(messages: &[ReplayMessage], protect_turns: usize) -> usize {
    if protect_turns == 0 {
        return messages.len();
    }
    let mut prompts_seen = 0usize;
    for idx in (0..messages.len()).rev() {
        if is_user_prompt(&messages[idx]) {
            prompts_seen += 1;
            if prompts_seen >= protect_turns {
                return idx;
            }
        }
    }
    0
}

pub fn compact_cost_token_threshold(context_window: Option<u64>) -> u64 {
    let window = match context_window {
        Some(w) if w > 0 => w,
        _ => COMPACT_COST_REFERENCE_WINDOW,
    };
    CACHE_MISS_COMPACT_TOKENS.max(window / 2)
}

pub fn compaction_pressure(
    estimated_tokens: u64,
    billed_tokens: Option<u64>,
    tokens_since_bill: u64,
) -> u64 {
    match billed_tokens {
        None => estimated_tokens,
        Some(billed) => estimated_tokens.max(billed.saturating_add(tokens_since_bill)),
    }
}

pub fn should_compact_for_cache_cost(
    billed_tokens: Option<u64>,
    cache_read_share: Option<f64>,
    context_window: Option<u64>,
) -> bool {
    should_compact_for_cache_cost_ext(billed_tokens, cache_read_share, context_window, false)
}

pub fn should_compact_for_cache_cost_ext(
    billed_tokens: Option<u64>,
    cache_read_share: Option<f64>,
    context_window: Option<u64>,
    followed_revision: bool,
) -> bool {
    if followed_revision {
        return false;
    }
    let Some(billed) = billed_tokens else {
        return false;
    };
    let Some(share) = cache_read_share else {
        return false;
    };
    if !share.is_finite() {
        return false;
    }
    billed >= compact_cost_token_threshold(context_window) && share < CACHE_MISS_COMPACT_SHARE
}

/// Detect provider context-window / prompt-too-long HTTP errors (`v0.1.80:compaction.ts`).
pub fn is_context_overflow_message(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "context_length_exceeded",
        "maximum context length",
        "prompt is too long",
        "too many tokens",
        "exceeds the context window",
        "exceeds the maximum",
        "context window exceeded",
        "request_too_large",
        "input is too long",
        "token limit",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
}

/// Reduced protection window when recovering from mid-turn context overflow.
pub fn overflow_protect_turns(messages: &[ReplayMessage]) -> usize {
    if protected_boundary(messages, PROTECT_TURNS) > 0 {
        PROTECT_TURNS
    } else if protected_boundary(messages, 1) > 0 {
        1
    } else {
        0
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileInventory {
    pub files_read: Vec<String>,
    pub files_modified: Vec<String>,
}

/// Deterministically extract read and modified file paths from tool calls (never relies on summarizer prose).
pub fn extract_file_inventory(messages: &[ReplayMessage]) -> FileInventory {
    let mut read_set = BTreeSet::new();
    let mut mod_set = BTreeSet::new();
    for msg in messages {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for block in blocks {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let Some(name) = block.get("name").and_then(Value::as_str) else {
                continue;
            };
            let Some(input) = block.get("input") else {
                continue;
            };
            match name {
                "read_file" => {
                    if let Some(p) = input.get("path").and_then(Value::as_str) {
                        read_set.insert(p.to_string());
                    }
                }
                "read_files" => {
                    if let Some(paths) = input.get("paths").and_then(Value::as_array) {
                        for p in paths {
                            if let Some(s) = p.as_str() {
                                read_set.insert(s.to_string());
                            }
                        }
                    }
                }
                "edit" | "edit_file" | "write_file" => {
                    if let Some(p) = input.get("path").and_then(Value::as_str) {
                        mod_set.insert(p.to_string());
                    }
                }
                _ => {}
            }
        }
    }
    FileInventory {
        files_read: read_set.into_iter().collect(),
        files_modified: mod_set.into_iter().collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummarizationPlan {
    pub evict_count: usize,
    pub start_index: usize,
    pub inventory: FileInventory,
    pub estimated_evicted_tokens: u64,
}

fn is_handoff_text(t: &str) -> bool {
    t.starts_with("<context-handoff") || t.starts_with("<compaction_handoff")
}

pub fn is_handoff_message(msg: &ReplayMessage) -> bool {
    match &msg.content {
        ReplayContent::Text(t) => is_handoff_text(t),
        ReplayContent::Blocks(blocks) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(is_handoff_text)
        }),
    }
}

/// Serialize evicted messages into a bounded plain-text transcript for summary compaction.
pub fn serialize_for_summary(messages: &[ReplayMessage], max_chars: usize) -> String {
    let cap = if max_chars == 0 {
        SUMMARY_SERIALIZE_MAX_CHARS
    } else {
        max_chars
    };
    let mut out = String::new();
    for msg in messages {
        let role = match msg.role {
            MessageRole::User => "USER",
            MessageRole::Assistant => "ASSISTANT",
        };
        let chunk = match &msg.content {
            ReplayContent::Text(t) => format!("[{role}]\n{t}\n\n"),
            ReplayContent::Blocks(blocks) => {
                let mut lines = Vec::new();
                for b in blocks {
                    match b.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = b.get("text").and_then(Value::as_str) {
                                lines.push(t.to_string());
                            }
                        }
                        "tool_use" => {
                            let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                            lines.push(format!(
                                "tool_use {name}({})",
                                b.get("input").unwrap_or(&Value::Null)
                            ));
                        }
                        "tool_result" => {
                            let c = b.get("content").and_then(Value::as_str).unwrap_or("");
                            let snippet: String = c.chars().take(600).collect();
                            lines.push(format!("tool_result: {snippet}"));
                        }
                        _ => {}
                    }
                }
                format!("[{role}]\n{}\n\n", lines.join("\n"))
            }
        };
        if out.chars().count() + chunk.chars().count() > cap {
            let rem = cap.saturating_sub(out.chars().count());
            out.extend(chunk.chars().take(rem));
            break;
        }
        out.push_str(&chunk);
    }
    out
}

/// Build the cheap-lane summarization prompt for `v0.1.80` handoff compaction.
pub fn summary_prompt(serialized: &str, inventory: &FileInventory) -> String {
    let read_list = if inventory.files_read.is_empty() {
        "(none)".to_string()
    } else {
        inventory.files_read.join(", ")
    };
    let mod_list = if inventory.files_modified.is_empty() {
        "(none)".to_string()
    } else {
        inventory.files_modified.join(", ")
    };
    format!(
        "Summarize the following earlier conversation turns concisely for continuing the coding task.\n\
         Preserve decisions, constraints, file paths, command results, errors, and open TODOs.\n\
         Do not invent facts. Files read: {read_list}. Files modified: {mod_list}.\n\n{serialized}"
    )
}

/// Format a deterministic `<context-handoff>` message carrying the summary + file inventory.
pub fn build_handoff_message(
    summary_body: &str,
    inventory: &FileInventory,
    sseq: u64,
) -> ReplayMessage {
    let mut sections = Vec::new();
    let trimmed = summary_body.trim();
    if !trimmed.is_empty() {
        sections.push(trimmed.to_string());
    }
    if !inventory.files_read.is_empty() || !inventory.files_modified.is_empty() {
        let mut inv_lines = vec!["<file-inventory>".to_string()];
        if !inventory.files_read.is_empty() {
            inv_lines.push(format!("read: {}", inventory.files_read.join(", ")));
        }
        if !inventory.files_modified.is_empty() {
            inv_lines.push(format!("modified: {}", inventory.files_modified.join(", ")));
        }
        inv_lines.push("</file-inventory>".to_string());
        sections.push(inv_lines.join("\n"));
    }
    let body = format!(
        "<context-handoff>\n{}\n</context-handoff>",
        sections.join("\n\n")
    );
    ReplayMessage {
        role: MessageRole::User,
        content: ReplayContent::Text(body),
        sseq,
        tokens: None,
    }
}

/// Plan a bounded summarization span respecting `PROTECT_TURNS` and skipping
/// degenerate single-handoff re-summarization.
pub fn plan_summarization_span(
    messages: &[ReplayMessage],
    usable_window: u64,
    current_fill_tokens: u64,
    explicit_compact: bool,
) -> Option<SummarizationPlan> {
    let high_mark = (usable_window as f64 * HIGH_WATER).floor() as u64;
    let low_mark = (usable_window as f64 * LOW_WATER).floor() as u64;
    if !explicit_compact && current_fill_tokens <= high_mark {
        return None;
    }

    let protected_start = protected_boundary(messages, PROTECT_TURNS);
    if protected_start == 0 {
        return None;
    }

    // Never summarize only the previous handoff alone.
    let start_index = if messages.first().is_some_and(is_handoff_message) {
        if protected_start <= 1 {
            return None;
        }
        0
    } else {
        0
    };

    let target_reclaim = if explicit_compact {
        1
    } else {
        current_fill_tokens.saturating_sub(low_mark).max(1)
    };
    let min_auto_batch = (usable_window as f64 * (HIGH_WATER - LOW_WATER)).floor() as u64;
    let goal = if explicit_compact {
        target_reclaim
    } else {
        target_reclaim.max(min_auto_batch)
    };

    let mut acc = 0u64;
    let mut evict_count = 0usize;
    for (idx, msg) in messages[start_index..protected_start].iter().enumerate() {
        let tok = estimate_message_tokens(msg);
        if !(idx == 0 && is_handoff_message(msg)) {
            acc = acc.saturating_add(tok);
        }
        evict_count = idx + 1;
        if acc >= goal && idx + 1 < protected_start {
            // Stop at a turn boundary so assistant tool_use isn't stranded before a user prompt.
            if is_user_prompt(&messages[start_index + evict_count]) {
                break;
            }
        }
    }

    if evict_count == 0 || (evict_count == 1 && is_handoff_message(&messages[start_index])) {
        return None;
    }
    let inventory = extract_file_inventory(&messages[start_index..start_index + evict_count]);
    Some(SummarizationPlan {
        evict_count,
        start_index,
        inventory,
        estimated_evicted_tokens: acc,
    })
}

/// Last-resort truncation count keeping at least the protected window intact when possible.
pub fn plan_last_resort_truncation(
    messages: &[ReplayMessage],
    usable_window: u64,
    current_fill_tokens: u64,
) -> usize {
    let low_mark = (usable_window as f64 * LOW_WATER).floor() as u64;
    let mut needed = current_fill_tokens.saturating_sub(low_mark);
    if needed == 0 {
        return 0;
    }
    let boundary = protected_boundary(messages, PROTECT_TURNS);
    let mut drop_count = 0usize;
    for idx in 0..boundary {
        needed = needed.saturating_sub(estimate_message_tokens(&messages[idx]));
        drop_count = idx + 1;
        if needed == 0 && drop_count < boundary && is_user_prompt(&messages[drop_count]) {
            break;
        }
    }
    drop_count
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmergencyOverflowTarget {
    pub sseq: u64,
    pub block_index: usize,
    pub chars: usize,
}

/// Sanctioned mid-turn exception (P3): pick largest unstubbed block in the failing tail turn.
pub fn plan_emergency_overflow_stub(messages: &[ReplayMessage]) -> Option<EmergencyOverflowTarget> {
    let mut best: Option<EmergencyOverflowTarget> = None;
    for msg in messages.iter().rev().take(4) {
        let ReplayContent::Blocks(blocks) = &msg.content else {
            continue;
        };
        for (idx, block) in blocks.iter().enumerate() {
            let ty = block.get("type").and_then(Value::as_str).unwrap_or("");
            let stubbed = block
                .get("stubbed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if ty != "tool_result" || stubbed {
                continue;
            }
            let chars = block
                .get("content")
                .and_then(Value::as_str)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            if best.as_ref().is_none_or(|b| chars > b.chars) {
                best = Some(EmergencyOverflowTarget {
                    sseq: msg.sseq,
                    block_index: idx,
                    chars,
                });
            }
        }
    }
    best
}
